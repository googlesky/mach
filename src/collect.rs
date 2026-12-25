//! `Collector`: reads `/proc` and `/sys` at three tick rates and computes deltas.
//! Contract: docs/PLAN.md sections 3.2, 4.
//!
//! The fast tick is every snapshot, medium every 2,
//! slow every 5. Numbers from the sparser ticks are kept between reads.
//! Processes are scanned on the medium tick (procs.rs), then grouped into apps (units.rs). The same tick joins TCP
//! (net.rs), socket owners and `/dev/dri` fds (procs.rs) and GPU (gpu.rs) into processes and apps.
//! NVML has its own schedule and does not wake a sleeping card.

use crate::diagnose::diagnose;
use crate::gpu::{GpuUse, Gpus};
use crate::history::Shared;
use crate::model::*;
use crate::net::{self, Flow, Flows};
use crate::procs::{Fds, Scanner};
use crate::units::Units;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_CPUS: usize = 4096;
const GAP_S: f64 = 3.0;

pub struct PsiRaw {
    pub avg10: f32,
    pub total_us: u64,
}

/// (some, full). A missing line is 0.
pub fn parse_psi(s: &str) -> (PsiRaw, PsiRaw) {
    let line = |tag: &str| {
        let mut r = PsiRaw { avg10: 0.0, total_us: 0 };
        for f in s.lines().find_map(|l| l.strip_prefix(tag)).unwrap_or("").split_whitespace() {
            if let Some(v) = f.strip_prefix("avg10=") {
                r.avg10 = v.parse().ok().filter(|v: &f32| v.is_finite()).unwrap_or(0.0);
            } else if let Some(v) = f.strip_prefix("total=") {
                r.total_us = v.parse().unwrap_or(0);
            }
        }
        r
    };
    (line("some "), line("full "))
}

/// Every error (ENOENT, EACCES, ENODEV, parse) becomes None.
pub fn read_num<T: FromStr>(p: &Path) -> Option<T> {
    fs::read_to_string(p).ok()?.trim().parse().ok()
}

fn read_text(p: &Path) -> Option<String> {
    Some(fs::read_to_string(p).ok()?.trim().to_string())
}

/// Reads into a reused buffer. On error the buffer is empty and the parser after it skips it.
fn slurp(root: &Path, rel: &str, buf: &mut String) -> bool {
    let mut raw = std::mem::take(buf).into_bytes();
    raw.clear();
    let ok = fs::File::open(root.join(rel)).and_then(|mut f| f.read_to_end(&mut raw)).is_ok();
    if !ok {
        raw.clear();
    }
    // Mount point names are raw bytes: one name that is not UTF-8 must not lose the whole file.
    *buf = String::from_utf8(raw).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    ok
}

/// Names of the entries in a directory, sorted by trailing number so that hwmon2 comes before hwmon10.
fn list(dir: &Path) -> Vec<String> {
    let Ok(rd) = fs::read_dir(dir) else { return Vec::new() };
    let mut v: Vec<String> = rd.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect();
    v.sort_by_cached_key(|n| {
        let stem = n.trim_end_matches(|c: char| c.is_ascii_digit());
        (stem.to_string(), n[stem.len()..].parse::<u64>().unwrap_or(0))
    });
    v
}

/// "0-15,32" into ranges.
pub fn parse_ranges(s: &str) -> Vec<(usize, usize)> {
    s.trim()
        .split(',')
        .filter_map(|p| {
            let (a, b) = p.split_once('-').unwrap_or((p, p));
            Some((a.parse().ok()?, b.parse().ok()?))
        })
        .collect()
}

/// Space separated fields, mountinfo style `\040` is decoded.
fn unoctal(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let oct = (b[i] == b'\\').then(|| s.get(i + 1..i + 4)).flatten().and_then(|o| u8::from_str_radix(o, 8).ok());
        match oct {
            Some(c) => {
                out.push(c);
                i += 4;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `part` as a percentage of `whole`, always within 0..=100.
fn share(part: f64, whole: f64) -> f32 {
    if whole > 0.0 { (part / whole * 100.0).clamp(0.0, 100.0) as f32 } else { 0.0 }
}

struct CpuSlot {
    prev: Option<[u64; 8]>,
    busy: f32,
    core_id: Option<u32>,
    kind: CoreKind,
    mhz: u16,
    throttle_count: Option<u64>,
    throttled: bool,
}

struct DiskPrev {
    name: Str,
    read: u64,
    written: u64,
    ticks: u64,
}

struct NetPrev {
    name: Str,
    kind: NetKind,
    rx: u64,
    tx: u64,
}

/// TCP per app: per-socket baselines, cgroup directory inodes and coverage relative to the cards.
struct Tcp {
    /// sock_diag always reads the real machine, so ask only when `root` is "/".
    live: bool,
    flows: Flows,
    /// A process's cgroup path → (last scan that saw it, directory inode). The inode is the socket's `cgroup id`.
    inodes: HashMap<Str, (u64, Option<u64>)>,
    n: u64,
    restat: f64,
    /// Physical card bytes and seconds accumulated since the last successful scan.
    card: (f64, f64),
    cov: f32,
}

impl Tcp {
    fn new(live: bool) -> Self {
        Self { live, flows: Flows::default(), inodes: HashMap::new(), n: 0, restat: 0.0, card: (0.0, 0.0), cov: 1.0 }
    }

    /// inode → app key, from the LEAF cgroup path of each process. Each path is stat'ed only once.
    fn by_cgroup(&mut self, cg_root: &Path, procs: &[Proc], cgs: &[Str]) -> HashMap<u64, Str> {
        self.n += 1;
        let n = self.n;
        let mut out = HashMap::new();
        for (p, cg) in procs.iter().zip(cgs) {
            let e = match self.inodes.get_mut(cg) {
                Some(e) if e.0 == n => continue,
                Some(e) => e,
                None => {
                    let dir = cg_root.join(cg.trim_start_matches('/'));
                    let ino = fs::metadata(dir).ok().map(|m| m.ino());
                    self.inodes.entry(cg.clone()).or_insert((n, ino))
                }
            };
            e.0 = n;
            if let Some(ino) = e.1 {
                out.insert(ino, p.app.clone());
            }
        }
        self.inodes.retain(|_, e| e.0 == n);
        out
    }
}

/// Adds non-local traffic to apps by the socket's cgroup, to processes by inode owner. When the kernel reports no
/// cgroup (0), the app comes from the owner. Returns the total bytes/second seen, unattributed traffic included.
fn credit(
    flows: &[Flow],
    by_cg: &HashMap<u64, Str>,
    owner: &HashMap<u32, ProcKey>,
    procs: &mut [Proc],
    apps: &mut [App],
) -> f64 {
    let mut seen = 0.0;
    for f in flows.iter().filter(|f| !f.local) {
        seen += f64::from(f.rx) + f64::from(f.tx);
        let mut app = by_cg.get(&f.cgroup);
        let key = owner.get(&f.ino);
        if let Some(i) = key.and_then(|k| procs.binary_search_by_key(&k.pid, |p| p.key.pid).ok())
            && let Some(p) = procs.get_mut(i).filter(|p| Some(&p.key) == key)
        {
            p.net_rx += f.rx;
            p.net_tx += f.tx;
            if f.cgroup == 0 {
                app = Some(&p.app);
            }
        }
        if let Some(app) = app
            && let Ok(i) = apps.binary_search_by(|a| a.key.cmp(app))
        {
            apps[i].net_rx += f.rx;
            apps[i].net_tx += f.tx;
        }
    }
    seen
}

/// Puts GPU use onto processes and apps. App: add up per card, then take the busiest card; two cards are not summed.
fn stamp_gpu(uses: &[GpuUse], procs: &mut [Proc], apps: &mut [App]) {
    let mut per_app: HashMap<(usize, usize), f32> = HashMap::new();
    for u in uses {
        let Ok(i) = procs.binary_search_by_key(&u.pid, |p| p.key.pid) else { continue };
        let Some(p) = procs.get_mut(i) else { continue };
        p.gpu = p.gpu.max(u.util);
        p.gpu_mem = p.gpu_mem.saturating_add(u.mem);
        let Ok(a) = apps.binary_search_by(|a| a.key.cmp(&p.app)) else { continue };
        apps[a].gpu_mem = apps[a].gpu_mem.saturating_add(u.mem);
        *per_app.entry((a, u.card)).or_default() += u.util;
    }
    for ((a, _), util) in per_app {
        apps[a].gpu = apps[a].gpu.max(util.min(100.0));
    }
}

/// Power per app (PLAN section 4). `power_share` follows CPU time; `watts` exists only when power can be measured.
/// `nvidia`: NVIDIA GPU share per process; card watts are added
/// only for a RAPL source: the battery measures everything.
fn split_power(apps: &mut [App], procs: &[Proc], sys: &Sys, nvidia: &[GpuUse]) {
    let cpu_sum: f64 = apps.iter().map(|a| f64::from(a.cpu)).sum();
    for a in apps.iter_mut() {
        a.power_share = if cpu_sum > 0.0 { (f64::from(a.cpu) / cpu_sum) as f32 } else { 0.0 };
    }
    let Some(p) = sys.power.watts.filter(|_| sys.power.src != PowerSrc::None) else { return };
    // Without enough samples to know the floor, treat the dynamic part as proportional to load.
    let active = sys.power.floor.map_or(p * sys.cpu.total / 100.0, |f| (p - f).max(0.0));
    let card: f32 = sys.gpus.iter().filter(|g| g.nvidia).filter_map(|g| g.watts).sum();
    let used: f32 = nvidia.iter().map(|u| u.util).sum();
    for a in apps.iter_mut() {
        a.watts = Some(active * a.power_share);
    }
    if sys.power.src != PowerSrc::Rapl || used <= 0.0 {
        return;
    }
    for u in nvidia {
        let Ok(i) = procs.binary_search_by_key(&u.pid, |p| p.key.pid) else { continue };
        let Some(app) = procs.get(i).map(|p| &p.app) else { continue };
        if let Ok(a) = apps.binary_search_by(|a| a.key.cmp(app))
            && let Some(w) = &mut apps[a].watts
        {
            *w += card * u.util / used;
        }
    }
}

pub struct Collector {
    root: PathBuf,
    buf: String,
    page: u64,
    n: u64,
    last_mono: Option<f64>,

    model: Str,
    p_cores: Vec<(usize, usize)>,
    e_cores: Vec<(usize, usize)>,
    cpu_all: Option<[u64; 8]>,
    cpus: Vec<CpuSlot>,
    pkg_throttle: Option<u64>,
    throttle_win: VecDeque<(f64, f64)>, // (ms throttled, seconds)

    vm: Option<[u64; 3]>, // pswpin, pswpout, oom_kill
    /// (when, how many processes, whether because of a cgroup's RAM limit).
    ooms: VecDeque<(f64, u64, bool)>,
    /// Sum of `oom` over the top level cgroups, and whether it rose on the previous tick.
    cg_oom: (Option<u64>, bool),
    psi_total: [Option<u64>; 7], // some/full of cpu, mem, io, then irq full
    disks: HashMap<Str, DiskPrev>,
    nets: HashMap<Str, NetPrev>,

    rapl: Option<(u64, u64)>, // (energy_uj, max_energy_range_uj)
    powers: VecDeque<(f64, f32)>,
    power_src: PowerSrc,

    labels: HashMap<(PathBuf, String), Option<String>>, // (label file, chip name)
    core_temps: HashMap<u32, i8>,
    pkg_temp: Option<f32>,
    disk_temps: Vec<(String, f32)>, // (controller "nvme0", °C)
    sensors: Arc<[Sensor]>,
    mounts: Arc<[Mount]>,
    bat: Option<Battery>,
    zram: Option<Zram>,
    sched_ext: Option<Str>,

    procs: Scanner,
    tcp: Tcp,
    fds: Fds,
    gpus: Gpus,
    pub(crate) units: Units,
    io_bytes: f32,
    /// Disk bytes and seconds since the previous medium tick, to compare with apps over the same span.
    disk_io: (f64, f64),
    apps: Arc<[App]>,
    watch: Option<ProcKey>,
    detail: Option<Detail>,
}

impl Collector {
    pub fn new(root: &Path) -> Self {
        let mut buf = String::new();
        slurp(root, "proc/cpuinfo", &mut buf);
        let model = buf
            .lines()
            .find(|l| l.starts_with("model name"))
            .and_then(|l| l.split_once(':'))
            .map_or("", |(_, v)| v.trim())
            .into();
        let ranges = |p: &str| parse_ranges(&read_text(&root.join(p)).unwrap_or_default());
        // RAPL is usually readable by root only: try once, give up on error.
        let rapl_dir = root.join("sys/class/powercap/intel-rapl:0");
        let rapl = read_num(&rapl_dir.join("energy_uj"))
            .map(|e| (e, read_num(&rapl_dir.join("max_energy_range_uj")).unwrap_or(0)));
        // SAFETY: sysconf takes no pointers.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        Self {
            root: root.to_path_buf(),
            buf,
            page: u64::try_from(page).ok().filter(|p| *p > 0).unwrap_or(4096),
            n: 0,
            last_mono: None,
            model,
            p_cores: ranges("sys/devices/cpu_core/cpus"),
            e_cores: ranges("sys/devices/cpu_atom/cpus"),
            cpu_all: None,
            cpus: Vec::new(),
            pkg_throttle: None,
            throttle_win: VecDeque::new(),
            vm: None,
            ooms: VecDeque::new(),
            cg_oom: (None, false),
            psi_total: [None; 7],
            disks: HashMap::new(),
            nets: HashMap::new(),
            rapl,
            powers: VecDeque::new(),
            power_src: PowerSrc::None,
            labels: HashMap::new(),
            core_temps: HashMap::new(),
            pkg_temp: None,
            disk_temps: Vec::new(),
            sensors: Arc::default(),
            mounts: Arc::default(),
            bat: None,
            zram: None,
            sched_ext: None,
            procs: Scanner::new(root),
            tcp: Tcp::new(root == Path::new("/")),
            fds: Fds::new(root),
            gpus: Gpus::new(root),
            units: Units::new(root),
            io_bytes: 1.0,
            disk_io: (0.0, 0.0),
            apps: Arc::default(),
            watch: None,
            detail: None,
        }
    }

    pub fn watch(&mut self, key: Option<ProcKey>) {
        self.watch = key;
    }

    /// The copy read in `tick`: this runs under the `Shared` lock, so it must not touch the disk.
    /// None until the next tick if `watch` just changed.
    pub fn detail(&self) -> Option<Detail> {
        self.detail.clone().filter(|d| Some(d.key) == self.watch)
    }

    pub fn tick(&mut self, mono: f64, wall: i64) -> Snapshot {
        let dt = self.last_mono.map_or(0.0, |l| (mono - l).max(0.0));
        self.last_mono = Some(mono);
        let gap = dt > GAP_S;
        // The span used to compute rates. None on the first tick and after a gap: only take new baselines.
        let span = (dt > 0.0 && !gap).then_some(dt);
        // After a gap, read the sparser ticks again too instead of keeping numbers from before the sleep.
        let medium = gap || self.n.is_multiple_of(2);
        let slow = gap || self.n.is_multiple_of(5);
        self.n += 1;

        let mut sys = Sys::default();
        // Read the counters first, right after taking `mono`: the medium group can take tens of ms (NVMe, WMI),
        // and reading in the middle of it would skew the real measured span away from `dt`.
        self.read_cpu(&mut sys);
        self.read_pkg_throttle(&mut sys.cpu, span, gap);
        self.read_mem(&mut sys.mem, mono, span);
        self.read_psi(&mut sys.psi, span);
        self.read_load(&mut sys);
        self.read_disks(&mut sys, span);
        self.read_nets(&mut sys, span);
        let rapl_w = self.read_rapl(span);
        sys.gpus = self.gpus.tick(mono, span.map_or(0.0, |d| d as f32));
        if gap {
            self.tcp.flows.reset();
            self.tcp.card = (0.0, 0.0);
            self.disk_io = (0.0, 0.0);
        } else if let Some(dt) = span {
            let (r, w) = sys.disk_io();
            self.disk_io = (self.disk_io.0 + (f64::from(r) + f64::from(w)) * dt, self.disk_io.1 + dt);
            let phys = sys.nets.iter().filter(|n| n.kind == NetKind::Phys);
            let rate: f64 = phys.map(|n| f64::from(n.rx) + f64::from(n.tx)).sum();
            self.tcp.card = (self.tcp.card.0 + rate * dt, self.tcp.card.1 + dt);
        }
        // Scan processes before the sysfs group: hwmon waits up to 45 ms and would skew the measuring window
        // if it ran first.
        if medium {
            self.procs.scan(mono, gap, self.cpus.len());
            // Nobody shares the freshly scanned list yet, so edit it in place: `Proc.app` must carry the final key.
            if let Some(list) = Arc::get_mut(&mut self.procs.procs) {
                self.apps = self.units.group(mono, gap, slow, self.cpus.len(), &sys.psi, list, &self.procs.cgs);
            }
            self.fds.tick(&self.procs.procs);
            self.read_tcp(mono);
            if self.gpus.cards.iter().any(|c| !c.nvidia) {
                self.fds.find_dri(mono, &self.procs.procs);
            }
            let mut uses = self.gpus.nvidia_uses();
            uses.extend_from_slice(&self.fds.intel);
            if let (Some(procs), Some(apps)) = (Arc::get_mut(&mut self.procs.procs), Arc::get_mut(&mut self.apps)) {
                stamp_gpu(&uses, procs, apps);
            }
            let seen: f32 = self.apps.iter().map(|a| a.io_r + a.io_w).sum();
            let (bytes, secs) = std::mem::take(&mut self.disk_io);
            let all = if secs > 0.0 { (bytes / secs) as f32 } else { 0.0 };
            // With nearly idle disks the ratio is just noise, and nobody needs it attributed.
            self.io_bytes = if all < 1048576.0 { 1.0 } else { (seen / all).clamp(0.0, 1.0) };
        } else if slow {
            self.units.refresh_slow(&sys.psi);
        }
        // A tree with no processes (fixture) keeps the thread count from loadavg.
        if !self.procs.procs.is_empty() {
            sys.n_procs = self.procs.procs.len() as u32;
            sys.n_threads = self.procs.n_threads;
        }
        sys.cov.io_procs = self.procs.io_procs;
        sys.cov.io_bytes = self.io_bytes;
        sys.cov.net_bytes = self.tcp.cov;
        if medium {
            self.read_freq();
        }
        if medium || slow {
            self.read_hwmon(slow);
        }
        if slow {
            self.read_core_throttle(gap);
            self.read_mounts();
            self.read_battery();
            self.read_zram();
            self.read_sched_ext();
            self.fds.read_dri(mono, gap, &self.gpus.cards);
        }
        self.set_power(&mut sys, mono, rapl_w);
        // Only on the medium tick: `apps` was just rebuilt and nobody shares it yet.
        if medium && let Some(apps) = Arc::get_mut(&mut self.apps) {
            split_power(apps, &self.procs.procs, &sys, &self.gpus.nvidia_uses());
        }
        for d in &mut sys.disks {
            d.temp = self.disk_temps.iter().find(|(c, _)| is_disk_of(&d.name, c)).map(|t| t.1);
        }

        sys.cpu.model = self.model.clone();
        sys.cpu.pkg_temp = self.pkg_temp;
        sys.cpu.cores = self
            .cpus
            .iter()
            .map(|c| Core {
                busy: c.busy,
                mhz: c.mhz,
                temp: c.core_id.and_then(|id| self.core_temps.get(&id).copied()),
                kind: c.kind,
                throttled: c.throttled,
            })
            .collect();
        sys.mounts = self.mounts.clone();
        sys.sensors = self.sensors.clone();
        sys.bat = self.bat.clone();
        sys.mem.zram = self.zram.clone();
        sys.sched_ext = self.sched_ext.clone();
        // When the viewed process changes, read at once without waiting for the medium tick.
        if medium || self.watch != self.detail.as_ref().map(|d| d.key) {
            self.detail = self.watch.and_then(|k| self.procs.detail(k, mono, wall));
        }

        Snapshot {
            seq: self.n,
            wall,
            dt: dt as f32,
            gap,
            sys,
            procs: self.procs.procs.clone(),
            apps: self.apps.clone(),
            ..Default::default()
        }
    }

    /// Call right after `group`, while nobody shares `procs` and `apps` yet.
    fn read_tcp(&mut self, mono: f64) {
        if !self.tcp.live {
            return;
        }
        let (Some(procs), Some(apps)) = (Arc::get_mut(&mut self.procs.procs), Arc::get_mut(&mut self.apps)) else {
            return;
        };
        for p in procs.iter_mut() {
            p.net_ok = self.fds.readable(p);
        }
        // On error keep the old baselines, every TCP number is 0 this tick.
        let Ok(socks) = net::tcp_socks() else { return };
        let flows = self.tcp.flows.update(mono, &socks);
        let cg_root = self.root.join("sys/fs/cgroup");
        let mut by_cg = self.tcp.by_cgroup(&cg_root, procs, &self.procs.cgs);
        // A restarted service keeps its path but changes inode: on
        // an unknown socket, stat again, at most once per 30 s.
        if mono - self.tcp.restat >= 30.0 && flows.iter().any(|f| f.cgroup != 0 && !by_cg.contains_key(&f.cgroup)) {
            self.tcp.restat = mono;
            self.tcp.inodes.clear();
            by_cg = self.tcp.by_cgroup(&cg_root, procs, &self.procs.cgs);
        }
        // Only look for owners of our own sockets that have bytes crossing a card.
        // SAFETY: getuid cannot fail.
        let uid = unsafe { libc::getuid() };
        let wanted: Vec<(u32, u64)> =
            flows.iter().filter(|f| !f.local && f.uid == uid).map(|f| (f.ino, f.cgroup)).collect();
        let live: HashSet<u32> = socks.iter().map(|s| s.ino).collect();
        let (tcp, cgs) = (&self.tcp, &self.procs.cgs);
        let cg_of = |i: usize| cgs.get(i).and_then(|c| tcp.inodes.get(c)?.1).unwrap_or(0);
        self.fds.resolve(mono, &wanted, procs, cg_of, &live);
        let seen = credit(&flows, &by_cg, &self.fds.owner, procs, apps);
        let (bytes, secs) = std::mem::take(&mut self.tcp.card);
        self.tcp.cov = net::coverage(self.tcp.cov, seen, bytes, secs);
    }

    fn read_cpu(&mut self, sys: &mut Sys) {
        /// (busy, [user, system, iowait, irq, steal]) in percent.
        fn delta(prev: Option<[u64; 8]>, cur: [u64; 8]) -> (f32, [f32; 5]) {
            let Some(prev) = prev else { return Default::default() };
            // Subtract field by field: iowait in /proc/stat can go backwards.
            let d: [f64; 8] = std::array::from_fn(|i| cur[i].saturating_sub(prev[i]) as f64);
            let [user, nice, system, idle, iowait, irq, softirq, steal] = d;
            let all: f64 = d.iter().sum();
            (
                share(all - idle - iowait, all),
                [user + nice, system, iowait, irq + softirq, steal].map(|v| share(v, all)),
            )
        }
        for c in &mut self.cpus {
            c.busy = 0.0; // an offline CPU has no line in /proc/stat any more
        }
        slurp(&self.root, "proc/stat", &mut self.buf);
        for line in self.buf.lines() {
            let mut it = line.split_ascii_whitespace();
            let Some(tag) = it.next() else { continue };
            if tag == "procs_running" || tag == "procs_blocked" {
                let v = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                if tag == "procs_running" {
                    sys.cpu.running = v;
                } else {
                    sys.cpu.blocked = v;
                }
                continue;
            }
            let Some(num) = tag.strip_prefix("cpu") else { continue };
            let cur: [u64; 8] = std::array::from_fn(|_| it.next().and_then(|v| v.parse().ok()).unwrap_or(0));
            if num.is_empty() {
                let (busy, [user, system, iowait, irq, steal]) = delta(self.cpu_all.replace(cur), cur);
                let c = &mut sys.cpu;
                (c.total, c.user, c.system, c.iowait, c.irq, c.steal) = (busy, user, system, iowait, irq, steal);
                continue;
            }
            let Some(i) = num.parse::<usize>().ok().filter(|i| *i < MAX_CPUS) else { continue };
            while self.cpus.len() <= i {
                let k = self.cpus.len();
                let within = |r: &[(usize, usize)]| r.iter().any(|&(a, b)| (a..=b).contains(&k));
                self.cpus.push(CpuSlot {
                    prev: None,
                    busy: 0.0,
                    // ponytail: with several sockets core_id repeats across packages,
                    // physical_package_id is needed in the key too.
                    core_id: read_num(&self.root.join(format!("sys/devices/system/cpu/cpu{k}/topology/core_id"))),
                    kind: if within(&self.p_cores) {
                        CoreKind::P
                    } else if within(&self.e_cores) {
                        CoreKind::E
                    } else {
                        CoreKind::Plain
                    },
                    mhz: 0,
                    throttle_count: None,
                    throttled: false,
                });
            }
            if let Some(slot) = self.cpus.get_mut(i) {
                slot.busy = delta(slot.prev.replace(cur), cur).0;
            }
        }
    }

    fn read_freq(&mut self) {
        for (i, c) in self.cpus.iter_mut().enumerate() {
            let p = self.root.join(format!("sys/devices/system/cpu/cpu{i}/cpufreq/scaling_cur_freq"));
            c.mhz = read_num::<u64>(&p).map_or(0, |khz| u16::try_from(khz / 1000).unwrap_or(u16::MAX));
        }
    }

    fn read_core_throttle(&mut self, gap: bool) {
        for (i, c) in self.cpus.iter_mut().enumerate() {
            let p = self.root.join(format!("sys/devices/system/cpu/cpu{i}/thermal_throttle/core_throttle_count"));
            let cur: Option<u64> = read_num(&p);
            c.throttled = !gap && matches!((c.throttle_count, cur), (Some(a), Some(b)) if b > a);
            c.throttle_count = cur;
        }
    }

    fn read_pkg_throttle(&mut self, cpu: &mut Cpu, span: Option<f64>, gap: bool) {
        let p = self.root.join("sys/devices/system/cpu/cpu0/thermal_throttle/package_throttle_total_time_ms");
        let cur: Option<u64> = read_num(&p);
        if gap {
            self.throttle_win.clear();
        }
        if let (Some(a), Some(b), Some(dt)) = (self.pkg_throttle, cur, span) {
            self.throttle_win.push_back((b.saturating_sub(a) as f64, dt));
            // Slides over real time: keeps about the last 5 seconds.
            while self.throttle_win.len() > 1 && self.throttle_win.iter().map(|w| w.1).sum::<f64>() > 5.5 {
                self.throttle_win.pop_front();
            }
        }
        self.pkg_throttle = cur;
        let (ms, s) = self.throttle_win.iter().fold((0.0, 0.0), |a, w| (a.0 + w.0, a.1 + w.1));
        if s > 0.0 {
            cpu.throttle_ms = (ms / s) as f32;
        }
    }

    fn read_mem(&mut self, m: &mut Mem, mono: f64, span: Option<f64>) {
        slurp(&self.root, "proc/meminfo", &mut self.buf);
        let (mut swap_free, mut cached, mut sreclaim) = (0, 0, 0);
        for line in self.buf.lines() {
            let Some((key, rest)) = line.split_once(':') else { continue };
            let slot = match key {
                "MemTotal" => &mut m.total,
                "MemAvailable" => &mut m.avail,
                "MemFree" => &mut m.free,
                "Cached" => &mut cached,
                "SReclaimable" => &mut sreclaim,
                "AnonPages" => &mut m.anon,
                "Shmem" => &mut m.shmem,
                "Dirty" => &mut m.dirty,
                "SwapTotal" => &mut m.swap_total,
                "SwapFree" => &mut swap_free,
                _ => continue,
            };
            let kb: u64 = rest.split_ascii_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0);
            *slot = kb.saturating_mul(1024);
        }
        m.cached = cached.saturating_add(sreclaim);
        m.swap_used = m.swap_total.saturating_sub(swap_free);

        if slurp(&self.root, "proc/vmstat", &mut self.buf) {
            let mut cur = [0u64; 3];
            for line in self.buf.lines() {
                let Some((key, v)) = line.split_once(' ') else { continue };
                let i = match key {
                    "pswpin" => 0,
                    "pswpout" => 1,
                    "oom_kill" => 2,
                    _ => continue,
                };
                cur[i] = v.trim().parse().unwrap_or(0);
            }
            let limit = self.cgroup_hit_limit();
            if let Some(prev) = self.vm.replace(cur) {
                let d: [u64; 3] = std::array::from_fn(|i| cur[i].saturating_sub(prev[i]));
                if let Some(dt) = span {
                    m.swap_in = (d[0] as f64 * self.page as f64 / dt) as f32;
                    m.swap_out = (d[1] as f64 * self.page as f64 / dt) as f32;
                }
                // The kill count is a count, not a rate: a gap still counts.
                if d[2] > 0 {
                    self.ooms.push_back((mono, d[2], limit));
                }
            }
        }
        self.ooms.retain(|o| mono - o.0 < 60.0);
        let count = |limit| {
            let n = self.ooms.iter().filter(|o| o.2 == limit).map(|o| o.1).sum::<u64>();
            u32::try_from(n).unwrap_or(u32::MAX)
        };
        (m.oom_60s, m.oom_limit_60s) = (count(false), count(true));
    }

    /// vmstat's `oom_kill` also counts processes killed because a container or service hit its own RAM limit while the
    /// machine had RAM to spare. Only that case raises `oom` in memory.events.
    /// The kernel raises `oom` before killing, so
    /// reading it after vmstat and remembering one extra tick misses nothing.
    /// ponytail: both kinds of OOM in the same second are all counted as the cgroup's.
    fn cgroup_hit_limit(&mut self) -> bool {
        let top = fs::read_dir(self.root.join("sys/fs/cgroup")).into_iter().flatten().flatten();
        let ooms = top.filter_map(|e| {
            let text = fs::read_to_string(e.path().join("memory.events")).ok()?;
            text.lines().find_map(|l| l.strip_prefix("oom ")?.trim().parse::<u64>().ok())
        });
        let sum = ooms.fold(0u64, u64::saturating_add);
        let (prev, before) = self.cg_oom;
        let now = prev.is_some_and(|p| sum > p);
        self.cg_oom = (Some(sum), now);
        now || before
    }

    fn read_psi(&mut self, p: &mut Pressure, span: Option<f64>) {
        let rate = |prev: &mut Option<u64>, cur: u64| match (prev.replace(cur), span) {
            (Some(a), Some(dt)) => share(cur.saturating_sub(a) as f64, dt * 1e6),
            _ => 0.0,
        };
        p.ok = true;
        let [c_some, c_full, m_some, m_full, i_some, i_full, irq] = &mut self.psi_total;
        for (file, out, ts, tf) in [
            ("proc/pressure/cpu", &mut p.cpu, c_some, c_full),
            ("proc/pressure/memory", &mut p.mem, m_some, m_full),
            ("proc/pressure/io", &mut p.io, i_some, i_full),
        ] {
            if !slurp(&self.root, file, &mut self.buf) || !self.buf.contains("total=") {
                p.ok = false;
                (*ts, *tf) = (None, None);
                continue;
            }
            let (some, full) = parse_psi(&self.buf);
            *out = Psi {
                some10: some.avg10,
                full10: full.avg10,
                some: rate(ts, some.total_us),
                full: rate(tf, full.total_us),
            };
        }
        // irq exists only when the kernel has CONFIG_IRQ_TIME_ACCOUNTING, its absence is not an error.
        if slurp(&self.root, "proc/pressure/irq", &mut self.buf) {
            let full = parse_psi(&self.buf).1;
            p.irq_full10 = full.avg10;
            *irq = Some(full.total_us);
        }
    }

    fn read_load(&mut self, sys: &mut Sys) {
        slurp(&self.root, "proc/loadavg", &mut self.buf);
        let mut it = self.buf.split_ascii_whitespace();
        for l in &mut sys.load {
            *l = it.next().and_then(|v| v.parse().ok()).filter(|v: &f32| v.is_finite()).unwrap_or(0.0);
        }
        sys.n_threads = it.next().and_then(|v| v.split_once('/')?.1.parse().ok()).unwrap_or(0);
        slurp(&self.root, "proc/uptime", &mut self.buf);
        sys.uptime = self
            .buf
            .split_ascii_whitespace()
            .next()
            .and_then(|v| v.parse().ok())
            .filter(|v: &f64| v.is_finite())
            .unwrap_or(0.0);
    }

    fn read_disks(&mut self, sys: &mut Sys, span: Option<f64>) {
        slurp(&self.root, "proc/diskstats", &mut self.buf);
        let mut old = std::mem::take(&mut self.disks);
        let block = self.root.join("sys/block");
        let mut zram_io = 0.0;
        for line in self.buf.lines() {
            let mut it = line.split_ascii_whitespace().skip(2);
            let Some(name) = it.next() else { continue };
            if ["loop", "ram", "dm-"].iter().any(|p| name.starts_with(p)) || !block.join(name).exists() {
                continue;
            }
            // Columns 6, 10, 13 (counting from major): sectors read, sectors written, ms busy.
            let mut f = [0u64; 10];
            for v in &mut f {
                *v = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
            }
            let cur = (f[2], f[6], f[9]);
            let prev = old.remove(name);
            let key: Str = prev.as_ref().map_or_else(|| name.into(), |p| p.name.clone());
            let mut d = Disk { name: key.clone(), ..Default::default() };
            if let (Some(p), Some(dt)) = (&prev, span) {
                d.read = (cur.0.saturating_sub(p.read) as f64 * 512.0 / dt) as f32;
                d.write = (cur.1.saturating_sub(p.written) as f64 * 512.0 / dt) as f32;
                d.busy = share(cur.2.saturating_sub(p.ticks) as f64, dt * 1000.0);
            }
            if name.starts_with("zram") {
                zram_io += d.read + d.write;
            } else {
                sys.disks.push(d);
            }
            self.disks.insert(key.clone(), DiskPrev { name: key, read: cur.0, written: cur.1, ticks: cur.2 });
        }
        sys.mem.swap_disk = (sys.mem.swap_in + sys.mem.swap_out - zram_io).max(0.0);
    }

    fn read_nets(&mut self, sys: &mut Sys, span: Option<f64>) {
        slurp(&self.root, "proc/net/dev", &mut self.buf);
        let mut old = std::mem::take(&mut self.nets);
        let class = self.root.join("sys/class/net");
        let mut virt = Net { name: "virtual".into(), kind: NetKind::Virt, up: true, ..Default::default() };
        for line in self.buf.lines() {
            // The two header lines have no ':'.
            let Some((name, rest)) = line.split_once(':') else { continue };
            let name = name.trim();
            if name == "lo" {
                continue;
            }
            let mut it = rest.split_ascii_whitespace().map(|v| v.parse::<u64>().unwrap_or(0));
            let (rx, tx) = (it.next().unwrap_or(0), it.nth(7).unwrap_or(0));
            let prev = old.remove(name);
            // A card's type is looked up in sysfs only once, a machine can have hundreds of veths.
            let (key, kind) = match &prev {
                Some(p) => (p.name.clone(), p.kind),
                None => (Str::from(name), net_kind(&class.join(name))),
            };
            let (mut drx, mut dtx) = (0.0, 0.0);
            if let (Some(p), Some(dt)) = (&prev, span) {
                drx = (rx.saturating_sub(p.rx) as f64 / dt) as f32;
                dtx = (tx.saturating_sub(p.tx) as f64 / dt) as f32;
            }
            if kind == NetKind::Virt {
                virt.links = virt.links.saturating_add(1);
                virt.rx += drx;
                virt.tx += dtx;
            } else {
                let up = read_text(&class.join(name).join("operstate")).is_none_or(|s| s != "down");
                sys.nets.push(Net { name: key.clone(), kind, links: 1, rx: drx, tx: dtx, up });
            }
            self.nets.insert(key.clone(), NetPrev { name: key, kind, rx, tx });
        }
        sys.nets.sort_by(|a, b| (a.kind != NetKind::Phys, &a.name).cmp(&(b.kind != NetKind::Phys, &b.name)));
        if virt.links > 0 {
            sys.nets.push(virt);
        }
    }

    fn read_rapl(&mut self, span: Option<f64>) -> Option<f32> {
        let mut rapl_w = None;
        if let Some((prev, max)) = self.rapl
            && let Some(cur) = read_num::<u64>(&self.root.join("sys/class/powercap/intel-rapl:0/energy_uj"))
        {
            // A smaller count means it wrapped past max_energy_range_uj.
            let d = if cur >= prev { Some(cur - prev) } else { max.checked_sub(prev).map(|r| r.saturating_add(cur)) };
            rapl_w = d.zip(span).map(|(d, dt)| (d as f64 / dt / 1e6) as f32).filter(|w| *w < 2000.0);
            self.rapl = Some((cur, max));
        }
        rapl_w
    }

    fn set_power(&mut self, sys: &mut Sys, mono: f64, rapl_w: Option<f32>) {
        let (src, watts) = if self.rapl.is_some() {
            (PowerSrc::Rapl, rapl_w)
        } else {
            match self.bat.as_ref().and_then(|b| b.watts) {
                Some(w) => (PowerSrc::Battery, Some(w)),
                None => (PowerSrc::None, None),
            }
        };
        if src != self.power_src {
            self.powers.clear();
            self.power_src = src;
        }
        if let Some(w) = watts {
            self.powers.push_back((mono, w));
        }
        self.powers.retain(|(t, _)| mono - t < 600.0);
        // The floor only means something with a full 60 samples.
        let floor = (self.powers.len() >= 60).then(|| self.powers.iter().fold(f32::MAX, |m, p| m.min(p.1)));
        sys.power = Power { src, watts, floor };
    }

    /// `slow`: also read NVMe temperatures. Each drive must ask its controller, so it waits up to 45 ms (no CPU cost).
    fn read_hwmon(&mut self, slow: bool) {
        self.core_temps.clear();
        self.pkg_temp = None;
        if slow {
            self.disk_temps.clear();
        }
        let mut sensors = Vec::new();
        let base = self.root.join("sys/class/hwmon");
        let chips: Vec<(PathBuf, String)> = list(&base)
            .into_iter()
            .filter_map(|d| {
                let dir = base.join(d);
                let name = read_text(&dir.join("name"))?;
                Some((dir, name))
            })
            .collect();
        // Two Dell chips read the same set of sensors. Pick by chip and do not touch the files of the dropped one:
        // reading dell_smm calls into SMM, which is very slow.
        let has_ddv = chips.iter().any(|c| c.1 == "dell_ddv");
        for (dir, chip) in &chips {
            let skip = chip.starts_with("BAT")
                || chip.starts_with("AC")
                || chip.starts_with("ucsi")
                || (has_ddv && chip == "dell_smm")
                || (chip == "nvme" && !slow);
            if skip {
                continue;
            }
            let files = list(dir);
            let inputs = |prefix: &str| {
                let prefix = prefix.to_string();
                files.iter().filter_map(move |f| {
                    let stem = f.strip_suffix("_input")?;
                    stem.strip_prefix(&prefix)?.parse::<u32>().ok().map(|_| stem)
                })
            };
            let value = |stem: &str| read_num::<i64>(&dir.join(format!("{stem}_input")));
            // Labels do not change and reading them over WMI takes a few ms, so remember them. The key includes the
            // chip name because an hwmon number can change owner.
            let labels = &mut self.labels;
            let mut label = |stem: &str| {
                let p = dir.join(format!("{stem}_label"));
                labels.entry((p.clone(), chip.clone())).or_insert_with(|| read_text(&p)).clone()
            };
            if chip == "nvme" {
                let ctrl = fs::read_link(dir.join("device")).ok();
                let ctrl = ctrl.as_deref().and_then(Path::file_name).and_then(|n| n.to_str());
                if let (Some(ctrl), Some(v)) = (ctrl, value("temp1")) {
                    self.disk_temps.push((ctrl.to_string(), v as f32 / 1000.0));
                }
                continue;
            }
            if chip == "coretemp" {
                for stem in inputs("temp") {
                    let (Some(l), Some(v)) = (label(stem), value(stem)) else { continue };
                    let c = v as f32 / 1000.0;
                    if let Some(id) = l.strip_prefix("Core ").and_then(|n| n.parse().ok()) {
                        self.core_temps.insert(id, c.clamp(-128.0, 127.0) as i8);
                    } else if l.starts_with("Package id") {
                        self.pkg_temp = Some(self.pkg_temp.map_or(c, |p| p.max(c)));
                    }
                }
                continue;
            }
            let nice = match chip.as_str() {
                "spd5118" => "RAM",
                c if c.starts_with("iwlwifi") => "Wi-Fi",
                c => c,
            };
            for (prefix, fan, scale) in [("temp", false, 1000.0), ("fan", true, 1.0)] {
                let many = inputs(prefix).count() > 1;
                for stem in inputs(prefix) {
                    let Some(v) = value(stem) else { continue };
                    let label: Str = match label(stem) {
                        Some(l) => l.into(),
                        None if many => format!("{nice} {}", stem.trim_start_matches(prefix)).into(),
                        None => nice.into(),
                    };
                    sensors.push(Sensor { label, fan, value: v as f32 / scale });
                }
            }
        }
        self.sensors = sensors.into();
    }

    fn read_mounts(&mut self) {
        slurp(&self.root, "proc/self/mountinfo", &mut self.buf);
        // (source device, mount point, type): keep the shortest mount point of each device.
        let mut found: Vec<(&str, String, &str)> = Vec::new();
        for line in self.buf.lines() {
            let Some((left, right)) = line.split_once(" - ") else { continue };
            let Some(at) = left.split(' ').nth(4) else { continue };
            let mut r = right.split(' ');
            let (Some(fs), Some(dev)) = (r.next(), r.next()) else { continue };
            if !["btrfs", "ext4", "xfs", "f2fs", "vfat", "ntfs3", "exfat"].contains(&fs) {
                continue;
            }
            let at = unoctal(at);
            match found.iter_mut().find(|m| m.0 == dev) {
                Some(m) if at.len() < m.1.len() => m.1 = at,
                Some(_) => {}
                None => found.push((dev, at, fs)),
            }
        }
        let block = self.root.join("sys/block");
        let dms: Vec<(String, String)> = list(&block)
            .into_iter()
            .filter(|n| n.starts_with("dm-"))
            .filter_map(|n| Some((read_text(&block.join(&n).join("dm/name"))?, n)))
            .collect();
        let mounts: Vec<Mount> = found
            .into_iter()
            .filter_map(|(dev, at, fs)| {
                let (total, used) = statvfs(&self.root.join(at.trim_start_matches('/')))?;
                let dm = dev
                    .strip_prefix("/dev/mapper/")
                    .and_then(|m| dms.iter().find(|d| d.0 == m).map(|d| d.1.as_str()))
                    .or_else(|| dev.strip_prefix("/dev/").filter(|d| d.starts_with("dm-")));
                let slaves = dm.map(|d| list(&block.join(d).join("slaves"))).unwrap_or_default();
                let mut shown = unoctal(dev);
                if !slaves.is_empty() {
                    shown = format!("{shown} ({})", slaves.join(", "));
                }
                Some(Mount { dev: shown.into(), at: at.into(), fs: fs.into(), total, used })
            })
            .collect();
        self.mounts = mounts.into();
    }

    fn read_battery(&mut self) {
        let base = self.root.join("sys/class/power_supply");
        // ponytail: only the first battery, a machine with two needs the capacities of all BAT* summed.
        let dir = list(&base).into_iter().find(|n| n.starts_with("BAT")).map(|n| base.join(n));
        self.bat = dir.map(|d| {
            let num = |f: &str| read_num::<i64>(&d.join(f));
            let status = match read_text(&d.join("status")).as_deref() {
                Some("Charging") => BatStatus::Charging,
                Some("Discharging") => BatStatus::Discharging,
                Some("Not charging") => BatStatus::NotCharging,
                Some("Full") => BatStatus::Full,
                _ => BatStatus::Unknown,
            };
            // Some drivers report a negative current while discharging.
            // ponytail: only the charge_*/current_now files are read,
            // a battery with only energy_*/power_now is left blank.
            let current = num("current_now")
                .map(|c| c.unsigned_abs() as f64)
                .filter(|c| *c > 0.0 && status == BatStatus::Discharging);
            Battery {
                status,
                pct: num("capacity").map_or(0.0, |p| p.clamp(0, 100) as f32),
                watts: current.zip(num("voltage_now")).map(|(c, v)| (v as f64 * c / 1e12) as f32),
                health: num("charge_full")
                    .zip(num("charge_full_design").filter(|d| *d > 0))
                    .map(|(f, d)| (f as f64 / d as f64 * 100.0) as f32),
                eta_min: current.zip(num("charge_now")).map(|(c, q)| (q as f64 / c * 60.0) as f32),
            }
        });
    }

    /// A scheduler can be switched on and off at run time, so read it again on the slow tick.
    fn read_sched_ext(&mut self) {
        let dir = self.root.join("sys/kernel/sched_ext");
        if read_text(&dir.join("state")).is_none_or(|s| s != "enabled") {
            self.sched_ext = None;
            return;
        }
        // "bpfland_1.1.5_x86_64_…": take just the name. If the name cannot be read, still report that there is one.
        let ops = read_text(&dir.join("root/ops")).unwrap_or_default();
        let name = ops.split('_').next().filter(|n| !n.is_empty()).unwrap_or("sched_ext");
        if self.sched_ext.as_deref() != Some(name) {
            self.sched_ext = Some(name.into());
        }
    }

    fn read_zram(&mut self) {
        let block = self.root.join("sys/block");
        let mut sum: Option<Zram> = None;
        for n in list(&block).iter().filter(|n| n.starts_with("zram")) {
            if !slurp(&block.join(n), "mm_stat", &mut self.buf) {
                continue;
            }
            let mut it = self.buf.split_ascii_whitespace().map(|v| v.parse::<u64>().unwrap_or(0));
            let z = sum.get_or_insert_default();
            z.orig = z.orig.saturating_add(it.next().unwrap_or(0));
            z.compr = z.compr.saturating_add(it.next().unwrap_or(0));
            z.used = z.used.saturating_add(it.next().unwrap_or(0));
        }
        self.zram = sum;
    }
}

/// "nvme0n1" belongs to controller "nvme0", while "nvme10n1" does not belong to "nvme1".
fn is_disk_of(disk: &str, ctrl: &str) -> bool {
    disk.strip_prefix(ctrl).is_some_and(|r| r.starts_with('n'))
}

fn net_kind(dir: &Path) -> NetKind {
    if dir.join("device").exists() {
        return NetKind::Phys;
    }
    let wireguard = read_text(&dir.join("uevent")).is_some_and(|u| u.lines().any(|l| l == "DEVTYPE=wireguard"));
    if wireguard || dir.join("tun_flags").exists() { NetKind::Tunnel } else { NetKind::Virt }
}

/// (total, used) in bytes.
fn statvfs(p: &Path) -> Option<(u64, u64)> {
    let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).ok()?;
    // SAFETY: statvfs is all integers, so zeroed memory is valid; both pointers live for the whole call.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    let block = s.f_frsize as u64;
    let total = (s.f_blocks as u64).saturating_mul(block);
    let free = (s.f_bfree as u64).saturating_mul(block);
    Some((total, total.saturating_sub(free)))
}

/// Seconds since boot, including time asleep (unlike `Instant`), so that gaps can be detected.
fn boottime() -> f64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: pointer to a valid local variable.
    unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut t) };
    t.tv_sec as f64 + t.tv_nsec as f64 / 1e9
}

pub fn spawn(root: PathBuf, shared: Arc<Mutex<Shared>>, wake: impl Fn() + Send + 'static) {
    let body = move || {
        let mut c = Collector::new(&root);
        let step = Duration::from_secs(1);
        let mut next = Instant::now();
        loop {
            let wall = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
            let mut s = c.tick(boottime(), wall);
            {
                let mut g = shared.lock().unwrap_or_else(PoisonError::into_inner);
                c.watch(g.watch);
                s.verdict = diagnose(&s, g.hist.leak());
                g.hist.push(s);
                g.detail = c.detail();
            }
            wake();
            next += step;
            // A tick that takes over 1 second drops the missed deadlines instead of queueing them.
            let now = Instant::now();
            while next <= now {
                next += step;
            }
            std::thread::sleep(next - now);
        }
    };
    if let Err(e) = std::thread::Builder::new().name("collect".into()).spawn(body) {
        eprintln!("{}", crate::i18n::trf("mach: could not create the collector thread: {e}", &[("e", &e)]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// A copy of tests/fixture in a temporary directory, removed even when an assert fails.
    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    impl Tmp {
        fn empty(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("mach-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Tmp(p)
        }
        fn fixture(name: &str) -> Self {
            fn copy(from: &Path, to: &Path) {
                fs::create_dir_all(to).unwrap();
                for e in fs::read_dir(from).unwrap() {
                    let e = e.unwrap();
                    if e.file_type().unwrap().is_dir() {
                        copy(&e.path(), &to.join(e.file_name()));
                    } else {
                        fs::copy(e.path(), to.join(e.file_name())).unwrap();
                    }
                }
            }
            let t = Self::empty(name);
            copy(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixture"), &t.0);
            t
        }
        fn put(&self, rel: &str, text: &str) {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
        fn sub(&self, rel: &str, from: &str, to: &str) {
            let s = fs::read_to_string(self.0.join(rel)).unwrap();
            assert!(s.contains(from), "{rel} does not contain {from}");
            self.put(rel, &s.replacen(from, to, 1));
        }
        fn rm(&self, rel: &str) {
            fs::remove_file(self.0.join(rel)).unwrap();
        }
    }

    fn near(a: f32, b: f32) {
        assert!((a - b).abs() <= b.abs() * 1e-4 + 1e-3, "{a} differs from {b}");
    }

    #[test]
    fn gauges_from_fixture() {
        let t = Tmp::fixture("gauges");
        let s = Collector::new(&t.0).tick(100.0, 5);
        let c = &s.sys.cpu;
        assert_eq!(c.cores.len(), 32);
        assert_eq!((c.running, c.blocked), (6, 1));
        assert_eq!((c.cores[0].kind, c.cores[15].kind, c.cores[16].kind), (CoreKind::P, CoreKind::P, CoreKind::E));
        assert_eq!((c.cores[0].mhz, c.cores[16].mhz), (4799, 800));
        // The "Core N" label is the core ID: cpu8 has core_id 16 (90°C), mistaking it for the logical number gives 82.
        assert_eq!((c.cores[0].temp, c.cores[1].temp, c.cores[8].temp), (Some(73), Some(73), Some(90)));
        assert_eq!(c.pkg_temp, Some(98.0));
        let m = &s.sys.mem;
        assert_eq!(m.total, 65_507_412 * 1024);
        assert_eq!(m.avail, 33_666_052 * 1024);
        assert_eq!(m.cached, (22_143_700 + 5_823_272) * 1024);
        assert_eq!(m.swap_used, (99_862_520 - 78_232_540) * 1024);
        assert_eq!(s.sys.load, [6.30, 4.90, 3.99]);
        assert_eq!(s.sys.n_threads, 7850);
        assert_eq!(s.sys.uptime, 1_057_789.25);
        assert!(s.sys.psi.ok);
        near(s.sys.psi.io.full10, 0.46);
        near(s.sys.psi.irq_full10, 0.05);
        assert!(s.procs.is_empty() && s.apps.is_empty());

        let fans: Vec<f32> = s.sys.sensors.iter().filter(|x| x.fan).map(|x| x.value).collect();
        assert_eq!(fans, [3440.0, 4316.0], "fan 4302 belongs to dell_smm");
        let temps: Vec<&str> = s.sys.sensors.iter().filter(|x| !x.fan).map(|x| &*x.label).collect();
        assert_eq!(temps.len(), 10, "8 from dell_ddv, RAM, Wi-Fi: {temps:?}");
        assert!(temps.contains(&"RAM") && temps.contains(&"Wi-Fi"));

        let b = s.sys.bat.unwrap();
        assert_eq!((b.status, b.pct), (BatStatus::NotCharging, 100.0));
        near(b.health.unwrap(), 6_493_000.0 / 8_052_000.0 * 100.0);
        assert!(b.watts.is_none() && b.eta_min.is_none(), "no watts when not discharging");
        assert_eq!(s.sys.power.src, PowerSrc::None);
    }

    #[test]
    fn both_dell_chips_labelled() {
        let t = Tmp::fixture("dell");
        t.put("sys/class/hwmon/hwmon6/fan1_label", "CPU Fan\n");
        t.put("sys/class/hwmon/hwmon6/fan2_label", "CPU Fan\n");
        let s = Collector::new(&t.0).tick(0.0, 0);
        assert_eq!(s.sys.sensors.iter().filter(|x| x.fan).count(), 2);
        // Without dell_ddv, dell_smm is used.
        t.put("sys/class/hwmon/hwmon5/name", "ucsi_x\n");
        let s = Collector::new(&t.0).tick(0.0, 0);
        assert!(s.sys.sensors.iter().any(|x| x.fan && x.value == 4302.0));
    }

    #[test]
    fn rates_need_two_reads_and_reset_on_gap() {
        let t = Tmp::fixture("rates");
        for d in ["nvme0n1", "nvme1n1", "nvme2n1", "dm-0", "zram0"] {
            fs::create_dir_all(t.0.join("sys/block").join(d)).unwrap();
        }
        fs::create_dir_all(t.0.join("sys/class/net/enp57s0u2/device")).unwrap();
        t.put("sys/class/net/wt0/uevent", "DEVTYPE=wireguard\nINTERFACE=wt0\n");
        fs::create_dir_all(t.0.join("ctl/nvme0")).unwrap();
        symlink(t.0.join("ctl/nvme0"), t.0.join("sys/class/hwmon/hwmon2/device")).unwrap();

        let mut c = Collector::new(&t.0);
        let s = c.tick(10.0, 0);
        let names: Vec<&str> = s.sys.disks.iter().map(|d| &*d.name).collect();
        assert_eq!(names, ["nvme2n1", "nvme0n1", "nvme1n1"], "partitions, dm and zram are skipped");
        assert_eq!(s.sys.disks[1].temp, Some(37.85));
        assert_eq!(s.sys.disks[0].temp, None);
        assert!(s.sys.disks.iter().all(|d| d.read == 0.0 && d.write == 0.0 && d.busy == 0.0));
        let kinds: Vec<(&str, NetKind)> = s.sys.nets.iter().map(|n| (&*n.name, n.kind)).collect();
        assert_eq!(kinds, [("enp57s0u2", NetKind::Phys), ("wt0", NetKind::Tunnel), ("virtual", NetKind::Virt)]);
        assert!(s.sys.nets.iter().all(|n| n.rx == 0.0 && n.tx == 0.0));
        assert_eq!(s.sys.cpu.total, 0.0);
        assert_eq!((s.sys.psi.io.some, s.sys.mem.swap_in, s.sys.cpu.throttle_ms), (0.0, 0.0, 0.0));

        // Add 2 seconds: disk, network, CPU, PSI, swap and throttle counters go up by known amounts.
        t.sub("proc/diskstats", "695520451", "695524547"); // +4096 sectors read
        t.sub("proc/diskstats", "6728567411", "6728575603"); // +8192 sectors written
        t.sub("proc/diskstats", "12170588", "12171588"); // +1000 ms busy
        t.sub("proc/net/dev", "1020673830325", "1020675830325"); // +2,000,000
        t.sub("proc/net/dev", "241168860", "241169860"); // veth0 +1000
        t.sub("proc/net/dev", "1319230168", "1319232168"); // podman0 +2000
        // total cpu: user +100, system +60, idle +600, iowait back 5, irq +20, softirq +20.
        t.sub(
            "proc/stat",
            "cpu  137043373 36926896 38602276 3125991931 5153573 8302601 1732557",
            "cpu  137043473 36926896 38602336 3125992531 5153568 8302621 1732577",
        );
        t.sub("proc/stat", "cpu1 3130736 317566 664905 100090576", "cpu1 3130836 317566 664905 100090676");
        t.sub("proc/pressure/io", "total=5074204907", "total=5074404907"); // +200 ms
        t.sub("proc/vmstat", "pswpin 4225113", "pswpin 4225123");
        t.sub("proc/vmstat", "oom_kill 0", "oom_kill 2");
        let throttle = "sys/devices/system/cpu/cpu0/thermal_throttle/package_throttle_total_time_ms";
        let base: u64 = read_num(&t.0.join(throttle)).unwrap();
        t.put(throttle, &(base + 600).to_string());

        let s = c.tick(12.0, 0);
        assert!(!s.gap);
        let d = &s.sys.disks[0];
        near(d.read, 4096.0 * 512.0 / 2.0);
        near(d.write, 8192.0 * 512.0 / 2.0);
        near(d.busy, 50.0);
        near(s.sys.nets[0].rx, 1_000_000.0);
        let v = &s.sys.nets[2];
        near(v.rx, 1500.0);
        assert!(v.links > 10);
        let cpu = &s.sys.cpu;
        near(cpu.total, 200.0 / 800.0 * 100.0);
        near(cpu.user, 100.0 / 800.0 * 100.0);
        near(cpu.system, 60.0 / 800.0 * 100.0);
        near(cpu.irq, 40.0 / 800.0 * 100.0);
        assert_eq!(cpu.iowait, 0.0, "a counter going backwards must not become a huge number");
        near(cpu.cores[1].busy, 50.0);
        near(cpu.throttle_ms, 300.0);
        near(s.sys.psi.io.some, 10.0);
        near(s.sys.mem.swap_in, 10.0 * c.page as f32 / 2.0);
        assert_eq!(s.sys.mem.oom_60s, 2);

        // Counters go backwards.
        t.sub("proc/net/dev", "1020675830325", "5");
        t.sub("proc/diskstats", "695524547", "1");
        let s = c.tick(13.0, 0);
        assert_eq!((s.sys.nets[0].rx, s.sys.disks[0].read), (0.0, 0.0));

        // Gap: every rate is 0, the next tick counts from the new baselines. An OOM older than 60 seconds expires.
        t.sub("proc/diskstats", "12171588", "12999999");
        t.put(throttle, &(base + 90_000).to_string());
        let s = c.tick(73.0, 0);
        assert!(s.gap);
        assert_eq!((s.sys.disks[0].busy, s.sys.cpu.throttle_ms, s.sys.mem.oom_60s), (0.0, 0.0, 0));
        t.sub("proc/net/dev", " 5 ", " 1005 ");
        let s = c.tick(74.0, 0);
        near(s.sys.nets[0].rx, 1000.0);
        // a dt of 0 must not be divided by
        let s = c.tick(74.0, 0);
        assert_eq!(s.sys.nets[0].rx, 0.0);
    }

    #[test]
    fn battery_discharging_and_broken_current() {
        let t = Tmp::fixture("battery");
        let dir = "sys/class/power_supply/BAT0";
        t.put(&format!("{dir}/status"), "Discharging\n");
        t.put(&format!("{dir}/current_now"), "-2000000\n");
        assert!(!t.0.join(dir).join("power_now").exists());
        let s = Collector::new(&t.0).tick(0.0, 0);
        let b = s.sys.bat.unwrap();
        near(b.watts.unwrap(), 12_416_000.0 * 2_000_000.0 / 1e12);
        near(b.eta_min.unwrap(), 6_493_000.0 / 2_000_000.0 * 60.0);
        assert_eq!(s.sys.power.src, PowerSrc::Battery);
        // Empty, then a read error (a directory, like ENODEV).
        for broken in ["", "dir"] {
            if broken.is_empty() {
                t.put(&format!("{dir}/current_now"), "");
            } else {
                t.rm(&format!("{dir}/current_now"));
                fs::create_dir(t.0.join(dir).join("current_now")).unwrap();
            }
            let b = Collector::new(&t.0).tick(0.0, 0).sys.bat.unwrap();
            assert!(b.watts.is_none() && b.eta_min.is_none() && b.health.is_some());
            assert_eq!(b.pct, 100.0);
        }
    }

    #[test]
    fn rapl_wraps_and_unreadable_rapl_is_none() {
        let t = Tmp::fixture("rapl");
        let dir = "sys/class/powercap/intel-rapl:0";
        fs::create_dir_all(t.0.join(dir).join("energy_uj")).unwrap(); // read error
        let mut c = Collector::new(&t.0);
        c.tick(0.0, 0);
        let s = c.tick(1.0, 0);
        assert_eq!((s.sys.power.src, s.sys.power.watts), (PowerSrc::None, None));

        fs::remove_dir(t.0.join(dir).join("energy_uj")).unwrap();
        t.put(&format!("{dir}/energy_uj"), "9000000\n");
        t.put(&format!("{dir}/max_energy_range_uj"), "10000000\n");
        let mut c = Collector::new(&t.0);
        assert_eq!(c.tick(0.0, 0).sys.power.watts, None);
        t.put(&format!("{dir}/energy_uj"), "5000000\n"); // wrap: 1 J + 5 J over 2 seconds
        let s = c.tick(2.0, 0);
        assert_eq!(s.sys.power.src, PowerSrc::Rapl);
        near(s.sys.power.watts.unwrap(), 3.0);
        assert_eq!(s.sys.power.floor, None);
    }

    #[test]
    fn empty_root_does_not_panic() {
        let t = Tmp::empty("empty");
        let mut c = Collector::new(&t.0);
        for i in 0..12 {
            let s = c.tick(f64::from(i), 0);
            assert!(!s.sys.psi.ok);
            assert!(s.sys.cpu.cores.is_empty() && s.sys.disks.is_empty() && s.sys.nets.is_empty());
            assert!(s.sys.bat.is_none() && s.sys.mem.zram.is_none() && s.sys.mounts.is_empty());
            assert_eq!((s.sys.cpu.total, s.sys.mem.total), (0.0, 0));
        }
    }

    #[test]
    fn psi_missing_line_or_file() {
        let (some, full) = parse_psi("some avg10=1.50 avg60=0.00 avg300=0.00 total=42\n");
        assert_eq!((some.avg10, some.total_us, full.avg10, full.total_us), (1.5, 42, 0.0, 0));
        let (some, full) = parse_psi("full avg10=nan total=7\n");
        assert_eq!((some.total_us, full.avg10, full.total_us), (0, 0.0, 7));

        let t = Tmp::fixture("psi");
        t.put("proc/pressure/cpu", "some avg10=3.00 avg60=0 avg300=0 total=1\n");
        t.rm("proc/pressure/irq");
        let s = Collector::new(&t.0).tick(0.0, 0);
        assert!(s.sys.psi.ok);
        assert_eq!((s.sys.psi.cpu.some10, s.sys.psi.cpu.full10, s.sys.psi.irq_full10), (3.0, 0.0, 0.0));
        t.rm("proc/pressure/memory");
        assert!(!Collector::new(&t.0).tick(0.0, 0).sys.psi.ok);
    }

    #[test]
    fn oom_of_a_cgroup_is_not_oom_of_the_machine() {
        let t = Tmp::fixture("cg-oom");
        let ev = "sys/fs/cgroup/machine.slice/memory.events";
        t.put(ev, "low 0\nhigh 0\nmax 9\noom 4\noom_kill 4\noom_group_kill 0\n");
        let mut c = Collector::new(&t.0);
        let got = |s: &Snapshot| (s.sys.mem.oom_60s, s.sys.mem.oom_limit_60s);
        assert_eq!(got(&c.tick(0.0, 0)), (0, 0), "counts from before the app was opened are ignored");
        t.sub(ev, "oom 4", "oom 5");
        t.sub("proc/vmstat", "oom_kill 0", "oom_kill 1");
        assert_eq!(got(&c.tick(1.0, 0)), (0, 1));
        // The kernel raises `oom` on this tick and only finishes the kill on the next.
        t.sub(ev, "oom 5", "oom 6");
        assert_eq!(got(&c.tick(2.0, 0)), (0, 1));
        t.sub("proc/vmstat", "oom_kill 1", "oom_kill 2");
        assert_eq!(got(&c.tick(3.0, 0)), (0, 2));
        // The whole machine ran out of RAM: the cgroup `oom` stands still.
        t.sub("proc/vmstat", "oom_kill 2", "oom_kill 5");
        assert_eq!(got(&c.tick(4.0, 0)), (3, 2));
    }

    #[test]
    fn swap_in_zram_is_not_disk_traffic_and_raid_counts_once() {
        let t = Tmp::fixture("swap-disk");
        let page = Collector::new(&t.0).page;
        for d in ["nvme2n1", "zram0", "md0"] {
            t.put(&format!("sys/block/{d}/size"), "0\n");
        }
        let line = |r: u64| format!("   9       0 md0 1 0 {r} 0 0 0 0 0 0 0 0\n");
        let disks = fs::read_to_string(t.0.join("proc/diskstats")).unwrap();
        t.put("proc/diskstats", &format!("{disks}{}", line(0)));
        let mut c = Collector::new(&t.0);
        c.tick(0.0, 0);
        // 1000 pages into swap: 750 pages sit in zram, 250 pages reach the real disk, read through md0 too.
        let sectors = |pages: u64| pages * page / 512;
        t.sub("proc/vmstat", "pswpin 4225113", "pswpin 4226113");
        t.sub("proc/diskstats", " 33803752 ", &format!(" {} ", 33_803_752 + sectors(750)));
        t.sub("proc/diskstats", "695520451", &(695_520_451 + sectors(250)).to_string());
        t.sub("proc/diskstats", &line(0), &line(sectors(250)));
        let s = c.tick(1.0, 0);
        let want = 250.0 * page as f32;
        near(s.sys.mem.swap_disk, want);
        near(s.sys.disk_io().0, want);
        assert!(s.sys.disks.iter().any(|d| &*d.name == "md0"), "RAID must still be listed");
        assert!(s.sys.disks.iter().all(|d| &*d.name != "zram0"));
    }

    #[test]
    fn a_mount_name_that_is_not_utf8_does_not_hide_the_others() {
        let t = Tmp::empty("raw");
        fs::write(t.0.join("raw"), b"one\n\xc9\nthree\n").unwrap();
        let mut buf = String::from("old");
        assert!(slurp(&t.0, "raw", &mut buf));
        assert_eq!(buf, "one\n\u{fffd}\nthree\n");
        assert!(!slurp(&t.0, "missing", &mut buf) && buf.is_empty());
    }

    #[test]
    fn mounts_and_zram() {
        let t = Tmp::fixture("mounts");
        t.put(
            "proc/self/mountinfo",
            "1 0 0:1 /@c /sys/block rw - btrfs /dev/mapper/crypt rw\n\
             2 0 0:1 /@ / rw,noatime shared:1 - btrfs /dev/mapper/crypt rw\n\
             3 0 0:2 / /proc rw - proc proc rw\n\
             4 0 8:1 / /gone rw - ext4 /dev/sda1 rw\n",
        );
        t.put("sys/block/dm-0/dm/name", "crypt\n");
        fs::create_dir_all(t.0.join("sys/block/dm-0/slaves/nvme1n1p1")).unwrap();
        t.put("sys/block/zram0/mm_stat", "  1000 300 400 0 0 0 0 0 0\n");
        let s = Collector::new(&t.0).tick(0.0, 0);
        assert_eq!(s.sys.mounts.len(), 1, "one row per device, a mount point where statvfs fails is dropped");
        let m = &s.sys.mounts[0];
        assert_eq!((&*m.at, &*m.dev, &*m.fs), ("/", "/dev/mapper/crypt (nvme1n1p1)", "btrfs"));
        assert!(m.total > 0 && m.used <= m.total);
        let z = s.sys.mem.zram.unwrap();
        assert_eq!((z.orig, z.compr, z.used), (1000, 300, 400));
        assert_eq!(unoctal(r"/mnt/a\040b"), "/mnt/a b");
        assert!(is_disk_of("nvme1n1", "nvme1") && !is_disk_of("nvme10n1", "nvme1"));
    }

    #[test]
    fn slow_groups_keep_values_and_share_arcs() {
        let t = Tmp::fixture("cadence");
        let mut c = Collector::new(&t.0);
        let a = c.tick(0.0, 0);
        let count = "sys/devices/system/cpu/cpu8/thermal_throttle/core_throttle_count";
        let n: u64 = read_num(&t.0.join(count)).unwrap();
        t.put(count, &(n + 1).to_string());
        let b = c.tick(1.0, 0);
        assert!(Arc::ptr_eq(&a.sys.sensors, &b.sys.sensors) && Arc::ptr_eq(&a.procs, &b.procs));
        assert_eq!((b.seq, b.sys.cpu.cores[8].temp, b.sys.cpu.cores[8].throttled), (2, Some(90), false));
        for i in 2..5 {
            c.tick(f64::from(i), 0);
        }
        let s = c.tick(5.0, 0);
        assert!(s.sys.cpu.cores[8].throttled && !s.sys.cpu.cores[0].throttled);
    }

    fn flow(ino: u32, cgroup: u64, local: bool, rx: f32, tx: f32) -> Flow {
        Flow { ino, uid: 1000, cgroup, local, rx, tx }
    }

    #[test]
    fn tcp_credit_by_cgroup_and_by_owner() {
        let key = |pid| ProcKey { pid, start: 1 };
        let mut procs: Vec<Proc> =
            [(5, "a"), (9, "b")].map(|(pid, app)| Proc { key: key(pid), app: app.into(), ..Proc::default() }).into();
        let mut apps: Vec<App> = ["a", "b"].map(|k| App { key: k.into(), ..App::default() }).into();
        let by_cg = HashMap::from([(100, Str::from("a")), (200, Str::from("b"))]);
        // inode 2 is held by pid 9; inode 3 records an old owner of pid 9 (different start) and must not be counted.
        let owner = HashMap::from([(2, key(9)), (3, ProcKey { pid: 9, start: 7 }), (4, key(5))]);
        let flows = [
            flow(1, 100, false, 10.0, 1.0),
            flow(2, 100, false, 20.0, 2.0),
            flow(3, 200, false, 40.0, 4.0),
            flow(4, 0, false, 80.0, 8.0),   // the kernel reports no cgroup: by inode owner
            flow(5, 0, false, 160.0, 16.0), // no cgroup, no owner: only in the total
            flow(6, 999, false, 320.0, 32.0),
            flow(2, 200, true, 1000.0, 1000.0), // local: not counted anywhere
        ];
        let seen = credit(&flows, &by_cg, &owner, &mut procs, &mut apps);
        assert_eq!(seen, 693.0);
        let apps: Vec<_> = apps.iter().map(|a| (a.net_rx, a.net_tx)).collect();
        assert_eq!(apps, [(110.0, 11.0), (40.0, 4.0)]);
        let procs: Vec<_> = procs.iter().map(|p| (p.net_rx, p.net_tx)).collect();
        assert_eq!(procs, [(80.0, 8.0), (20.0, 2.0)]);
    }

    #[test]
    fn tcp_cgroup_inodes_are_cached_and_dropped() {
        let dir = std::env::temp_dir().join(format!("mach-cgino-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("a.slice/tab(1).scope")).unwrap();
        let ino = fs::metadata(dir.join("a.slice/tab(1).scope")).unwrap().ino();
        let procs: Vec<Proc> = ["x", "y"].map(|app| Proc { app: app.into(), ..Proc::default() }).into();
        let cgs: Vec<Str> = vec!["/a.slice/tab(1).scope".into(), "/gone.scope".into()];
        let mut t = Tcp::new(false);
        assert_eq!(t.by_cgroup(&dir, &procs, &cgs), HashMap::from([(ino, Str::from("x"))]));
        // Already stat'ed, so the disk is not touched again.
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(t.by_cgroup(&dir, &procs, &cgs).len(), 1);
        assert_eq!(t.inodes.len(), 2);
        assert!(t.by_cgroup(&dir, &[], &[]).is_empty() && t.inodes.is_empty());
    }

    /// Compare on a real machine: `cargo test --release tcp_vs_card -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn machine_tcp_vs_card() {
        let mut c = Collector::new(Path::new("/"));
        let (mut apps_sum, mut card_sum) = (0.0f64, 0.0f64);
        let mut top = String::new();
        for i in 0..12 {
            let s = c.tick(boottime(), 0);
            // The first two ticks only take baselines.
            if i >= 2 {
                let phys = s.sys.nets.iter().filter(|n| n.kind == NetKind::Phys);
                card_sum += phys.map(|n| f64::from(n.rx + n.tx)).sum::<f64>();
                apps_sum += s.apps.iter().map(|a| f64::from(a.net_rx + a.net_tx)).sum::<f64>();
                let mut v: Vec<&App> = s.apps.iter().filter(|a| a.net_rx + a.net_tx > 0.0).collect();
                v.sort_by(|a, b| (b.net_rx + b.net_tx).total_cmp(&(a.net_rx + a.net_tx)));
                let v = v.iter().take(5).map(|a| format!("{} {:.0}", a.key, a.net_rx + a.net_tx));
                top = format!("cov {:.2}; {}", s.sys.cov.net_bytes, v.collect::<Vec<_>>().join(", "));
                let who = s.procs.iter().filter(|p| p.net_rx + p.net_tx > 0.0);
                let who = who.map(|p| format!("{}/{} {:.0}", p.name, p.key.pid, p.net_rx + p.net_tx));
                top = format!("{top}\nprocess: {}", who.collect::<Vec<_>>().join(", "));
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        println!("app {:.0} B/s, card {:.0} B/s, ratio {:.2}", apps_sum / 10.0, card_sum / 10.0, apps_sum / card_sum);
        println!("{top}");
    }

    #[test]
    fn gpu_takes_the_busiest_card_not_the_sum() {
        let mut procs: Vec<Proc> = [(1, "a"), (2, "a"), (3, "b")]
            .map(|(pid, app)| Proc { key: ProcKey { pid, start: 1 }, app: app.into(), ..Proc::default() })
            .into();
        let mut apps: Vec<App> = ["a", "b"].map(|k| App { key: k.into(), ..App::default() }).into();
        let used = |card, pid, util, mem| GpuUse { card, pid, util, mem };
        let uses = [
            used(0, 1, 30.0, 100),
            used(0, 2, 20.0, 50),
            used(1, 1, 40.0, 0),
            used(1, 2, 5.0, 0),
            used(0, 3, 70.0, 7),
            used(0, 3, 60.0, 1), // two NVIDIA cards with the same card number are added, then clamped to 100
            used(0, 99, 90.0, 9),
        ];
        stamp_gpu(&uses, &mut procs, &mut apps);
        let procs: Vec<_> = procs.iter().map(|p| (p.gpu, p.gpu_mem)).collect();
        assert_eq!(procs, [(40.0, 100), (20.0, 50), (70.0, 8)]);
        let apps: Vec<_> = apps.iter().map(|a| (a.gpu, a.gpu_mem)).collect();
        assert_eq!(apps, [(50.0, 150), (100.0, 8)]);
    }

    /// `cargo test --release machine_gpu -- --ignored --nocapture`.
    #[test]
    #[ignore = "reads the real GPU"]
    fn machine_gpu() {
        let mut c = Collector::new(Path::new("/"));
        let mut s = c.tick(boottime(), 0);
        for _ in 0..30 {
            std::thread::sleep(Duration::from_secs(1));
            s = c.tick(boottime(), 0);
        }
        for g in &s.sys.gpus {
            let (used, total) = (g.mem_used >> 20, g.mem_total >> 20);
            println!(
                "{}: asleep {}, util {:.0}%, {used}/{total} MiB, {:?} W, {:?}°C",
                g.name, g.asleep, g.util, g.watts, g.temp
            );
        }
        // nvidia-smi wakes a sleeping card: ask only while it is awake.
        if s.sys.gpus.iter().any(|g| g.nvidia && !g.asleep) {
            let q = ["--query-gpu=utilization.gpu,memory.used,power.draw", "--format=csv,noheader"];
            if let Ok(o) = std::process::Command::new("nvidia-smi").args(q).output() {
                println!("nvidia-smi: {}", String::from_utf8_lossy(&o.stdout).trim());
            }
        }
        let mut apps: Vec<&App> = s.apps.iter().filter(|a| a.gpu > 0.0 || a.gpu_mem > 0).collect();
        apps.sort_by(|a, b| b.gpu.total_cmp(&a.gpu).then(b.gpu_mem.cmp(&a.gpu_mem)));
        for a in apps.iter().take(5) {
            println!("{:<40} {:.1}% {} MiB", a.key, a.gpu, a.gpu_mem >> 20);
        }
    }

    #[test]
    fn power_split_by_hand() {
        let procs: Vec<Proc> = [(1, "a"), (2, "b")]
            .map(|(pid, app)| Proc { key: ProcKey { pid, start: 1 }, app: app.into(), ..Proc::default() })
            .into();
        let apps = || -> Vec<App> {
            [("a", 30.0), ("b", 90.0)].map(|(k, cpu)| App { key: k.into(), cpu, ..App::default() }).into()
        };
        let mut sys = Sys::default();
        sys.cpu.total = 50.0;
        sys.gpus = vec![Gpu { nvidia: true, watts: Some(40.0), ..Gpu::default() }, Gpu::default()];
        let nv = [GpuUse { card: 0, pid: 1, util: 10.0, mem: 0 }, GpuUse { card: 0, pid: 2, util: 30.0, mem: 0 }];
        let split = |src, watts, floor, sys: &mut Sys| {
            sys.power = Power { src, watts, floor };
            let mut a = apps();
            split_power(&mut a, &procs, sys, &nv);
            a.iter().map(|a| (a.power_share, a.watts)).collect::<Vec<_>>()
        };
        // No source: only the shares, no invented watts even though the card reports 40 W.
        assert_eq!(split(PowerSrc::None, None, None, &mut sys), [(0.25, None), (0.75, None)]);
        assert_eq!(split(PowerSrc::Rapl, None, None, &mut sys), [(0.25, None), (0.75, None)]);
        // RAPL, no floor yet: 80 W × 50% = 40 W dynamic, plus the card's 40 W split 1:3.
        assert_eq!(split(PowerSrc::Rapl, Some(80.0), None, &mut sys), [(0.25, Some(20.0)), (0.75, Some(60.0))]);
        // With a 60 W floor: 20 W dynamic.
        assert_eq!(split(PowerSrc::Rapl, Some(80.0), Some(60.0), &mut sys), [(0.25, Some(15.0)), (0.75, Some(45.0))]);
        // The battery measures the whole machine, card included: not added again. Below the floor it is 0.
        assert_eq!(split(PowerSrc::Battery, Some(80.0), Some(60.0), &mut sys), [(0.25, Some(5.0)), (0.75, Some(15.0))]);
        assert_eq!(split(PowerSrc::Battery, Some(50.0), Some(60.0), &mut sys), [(0.25, Some(0.0)), (0.75, Some(0.0))]);
        let mut idle = vec![App::default()];
        split_power(&mut idle, &[], &Sys::default(), &[]);
        assert_eq!(idle[0].power_share, 0.0);
    }

    #[test]
    fn sched_ext_follows_the_kernel() {
        let dir = std::env::temp_dir().join(format!("mach-scx-{}", std::process::id()));
        let scx = dir.join("sys/kernel/sched_ext");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(scx.join("root")).unwrap();
        let mut c = Collector::new(&dir);
        let mut read = |state: &str, ops: &str| {
            fs::write(scx.join("state"), state).unwrap();
            fs::write(scx.join("root/ops"), ops).unwrap();
            c.read_sched_ext();
            c.sched_ext.clone()
        };
        let a = read("enabled\n", "bpfland_1.1.5_x86_64_unknown_linux_gnu\n").unwrap();
        assert_eq!(&*a, "bpfland");
        // The same name keeps the same Arc so history shares it.
        assert!(Arc::ptr_eq(&a, &read("enabled", "bpfland_1.1.6").unwrap()));
        assert_eq!(read("enabled", "lavd").as_deref(), Some("lavd"));
        assert_eq!(read("enabled", "").as_deref(), Some("sched_ext"));
        assert_eq!(read("disabled", "lavd"), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
