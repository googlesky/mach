//! The collector for Windows and macOS, on top of `sysinfo`. `collect.rs` is its Linux counterpart and has the same
//! interface. What these systems do not tell stays `None`, `ok = false` or zero, and the interface leaves it out.

use crate::model::*;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use sysinfo::{
    Components, CpuRefreshKind, DiskRefreshKind, Disks, Gpus, InterfaceOperationalState, MemoryRefreshKind, Networks,
    Process, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, Uid, UpdateKind, Users,
};

/// Same limit as on Linux: longer than this between two ticks means the machine slept.
const GAP_S: f64 = 3.0;

pub struct Collector {
    sys: System,
    disks: Option<Disks>,
    nets: Option<Networks>,
    parts: Option<Components>,
    cards: Option<Gpus>,
    users: Option<Users>,
    me: Option<Uid>,
    n: u64,
    last_mono: Option<f64>,
    /// When the processes were last read, and what they had used by then: CPU milliseconds, bytes read and written.
    scanned: f64,
    used: HashMap<ProcKey, (u64, (u64, u64))>,
    disk_prev: HashMap<Str, (u64, u64)>,
    net_prev: HashMap<Str, (u64, u64)>,
    /// Text of a process, made once and shared by all snapshots.
    texts: HashMap<ProcKey, Text>,
    procs: Arc<[Proc]>,
    apps: Arc<[App]>,
    mounts: Arc<[Mount]>,
    sensors: Arc<[Sensor]>,
    gpus: Vec<Gpu>,
    watch: Option<ProcKey>,
}

#[derive(Clone)]
struct Text {
    name: Str,
    cmd: Str,
    user: Str,
    app: AppId,
}

#[derive(Clone, Debug, PartialEq)]
struct AppId {
    key: Str,
    name: Str,
    kind: AppKind,
}

impl Collector {
    /// `_root` is where Linux finds `/proc` and `/sys`.
    pub fn new(_root: &Path) -> Self {
        let mut sys = System::new().expect("Windows and macOS are supported by sysinfo");
        sys.refresh_cpu_specifics(CpuRefreshKind::everything());
        Self {
            sys,
            disks: Disks::new().ok(),
            nets: Networks::new().ok(),
            parts: Components::new().ok(),
            cards: Gpus::new().ok(),
            users: Users::new_with_refreshed_list().ok(),
            me: None,
            n: 0,
            last_mono: None,
            scanned: 0.0,
            used: HashMap::new(),
            disk_prev: HashMap::new(),
            net_prev: HashMap::new(),
            texts: HashMap::new(),
            procs: Arc::default(),
            apps: Arc::default(),
            mounts: Arc::default(),
            sensors: Arc::default(),
            gpus: Vec::new(),
            watch: None,
        }
    }

    pub fn tick(&mut self, mono: f64, wall: i64) -> Snapshot {
        let dt = self.last_mono.map_or(0.0, |l| (mono - l).max(0.0));
        self.last_mono = Some(mono);
        let gap = dt > GAP_S;
        let span = (dt > 0.0 && !gap).then_some(dt);
        let mut sys = Sys::default();
        self.read_cpu(&mut sys);
        self.read_mem(&mut sys.mem);
        self.read_disks(&mut sys, span);
        self.read_nets(&mut sys, span);
        if gap || self.n.is_multiple_of(2) {
            self.scan(mono, gap);
            self.read_gpus();
        }
        if gap || self.n.is_multiple_of(5) {
            self.read_sensors();
        }
        self.n += 1;

        let package = self.sensors.iter().filter(|s| is_cpu_sensor(&s.label)).map(|s| s.value).reduce(f32::max);
        sys.cpu.pkg_temp = package;
        sys.gpus = self.gpus.clone();
        sys.sensors = self.sensors.clone();
        sys.mounts = self.mounts.clone();
        sys.n_procs = self.procs.len() as u32;
        sys.n_threads = self.procs.iter().map(|p| p.threads).sum();
        let readable = self.procs.iter().filter(|p| p.io_ok).count() as u32;
        sys.cov = Coverage { io_procs: (readable, sys.n_procs), io_bytes: 1.0, net_bytes: 0.0 };
        Snapshot {
            seq: self.n,
            wall,
            dt: dt as f32,
            gap,
            sys,
            procs: self.procs.clone(),
            apps: self.apps.clone(),
            ..Snapshot::default()
        }
    }

    pub fn watch(&mut self, key: Option<ProcKey>) {
        self.watch = key;
    }

    pub fn detail(&mut self) -> Option<Detail> {
        let key = self.watch?;
        let p = self.sys.process(sysinfo::Pid::from_u32(u32::try_from(key.pid).ok()?))?;
        if p.start_time() != key.start {
            return None;
        }
        let path = |p: Option<&Path>| p.map_or(String::new(), |p| p.display().to_string());
        let io = p.disk_usage();
        Some(Detail {
            key,
            exe: path(p.exe()),
            cwd: path(p.cwd()),
            fds: p.open_files().unwrap_or(0) as u32,
            read_total: io.total_read_bytes,
            write_total: io.total_written_bytes,
            started_wall: p.start_time() as i64,
            ..Detail::default()
        })
    }

    fn read_cpu(&mut self, sys: &mut Sys) {
        self.sys.refresh_cpu_specifics(CpuRefreshKind::everything());
        let cpus = self.sys.cpus();
        sys.cpu.model = cpus.first().map_or("", |c| c.brand().trim()).into();
        sys.cpu.cores = cpus
            .iter()
            .map(|c| Core { busy: pct(c.usage()), mhz: c.frequency().min(u16::MAX.into()) as u16, ..Core::default() })
            .collect();
        sys.cpu.total = pct(self.sys.global_cpu_usage());
        sys.uptime = System::uptime().unwrap_or(0) as f64;
        // Windows has no load average, and sysinfo only imitates one.
        if cfg!(unix)
            && let Ok(l) = System::load_average()
        {
            sys.load = [l.one as f32, l.five as f32, l.fifteen as f32];
        }
    }

    fn read_mem(&mut self, m: &mut Mem) {
        self.sys.refresh_memory_specifics(MemoryRefreshKind::everything());
        m.total = self.sys.total_memory();
        // macOS counts active pages as available, so `available_memory` there is far too high.
        m.anon = self.sys.used_memory().min(m.total);
        m.avail = m.total - m.anon;
        m.free = self.sys.free_memory().min(m.avail);
        m.cached = m.avail - m.free;
        m.swap_total = self.sys.total_swap();
        m.swap_used = self.sys.used_swap();
    }

    fn read_disks(&mut self, sys: &mut Sys, span: Option<f64>) {
        let Some(disks) = &mut self.disks else { return };
        // Asking for the free space of every volume is slow, and it hardly changes.
        let full = self.n.is_multiple_of(10);
        let kind = DiskRefreshKind::nothing().with_io_usage();
        disks.refresh_specifics(true, if full { DiskRefreshKind::everything() } else { kind });
        let mut mounts = Vec::new();
        let mut seen = HashMap::new();
        for d in disks.iter() {
            let at: Str = d.mount_point().display().to_string().into();
            // Parts of the startup disk on macOS, which `/` stands for already: same size, same counters.
            if at.starts_with("/System/Volumes/") {
                continue;
            }
            // A Windows volume often has no label, but always has a letter.
            let name = d.name().to_string_lossy();
            let name: Str =
                if cfg!(windows) || name.is_empty() { at.trim_end_matches('\\').into() } else { name.into() };
            let (total, free) = (d.total_space(), d.available_space());
            let fs = d.file_system().to_string_lossy().as_ref().into();
            mounts.push(Mount { dev: name.clone(), at, fs, total, used: total.saturating_sub(free) });
            let io = d.usage();
            seen.entry(name).or_insert((io.total_read_bytes, io.total_written_bytes));
        }
        mounts.dedup_by(|b, a| a.dev == b.dev && a.total == b.total);
        if full {
            self.mounts = mounts.into();
        }
        for (name, now) in &seen {
            let (read, write) = rates(self.disk_prev.get(name), *now, span);
            sys.disks.push(Disk { name: name.clone(), read, write, busy: f32::NAN, temp: None });
        }
        sys.disks.sort_by(|a, b| a.name.cmp(&b.name));
        self.disk_prev = seen;
    }

    fn read_nets(&mut self, sys: &mut Sys, span: Option<f64>) {
        let Some(nets) = &mut self.nets else { return };
        nets.refresh(true);
        let mut seen = HashMap::new();
        let mut virt = Net { name: "virtual".into(), kind: NetKind::Virt, ..Net::default() };
        for (name, d) in nets.iter() {
            let name = name.to_string_lossy();
            let Some(kind) = net_kind(&name) else { continue };
            let name: Str = name.into();
            let now = (d.total_received(), d.total_transmitted());
            let (rx, tx) = rates(self.net_prev.get(&name), now, span);
            seen.insert(name.clone(), now);
            let up = d.operational_state() == InterfaceOperationalState::Up;
            if kind == NetKind::Virt {
                (virt.rx, virt.tx, virt.links, virt.up) = (virt.rx + rx, virt.tx + tx, virt.links + 1, virt.up | up);
            } else if now != (0, 0) {
                sys.nets.push(Net { name, kind, links: 1, rx, tx, up });
            }
        }
        sys.nets.sort_by(|a, b| (a.kind as u8, &a.name).cmp(&(b.kind as u8, &b.name)));
        if virt.links > 0 {
            sys.nets.push(virt);
        }
        self.net_prev = seen;
    }

    fn read_gpus(&mut self) {
        let Some(cards) = &mut self.cards else { return };
        cards.refresh(true);
        self.gpus = cards
            .iter()
            .map(|g| Gpu {
                name: g.model().or(g.vendor()).unwrap_or("GPU").into(),
                nvidia: g.vendor().is_some_and(|v| v.to_ascii_lowercase().contains("nvidia")),
                util: g.usage().map_or(0.0, pct),
                // No reading, as in most virtual machines, is not a load of 0%.
                asleep: g.usage().is_none(),
                mem_used: g.used_memory().unwrap_or(0),
                mem_total: g.total_memory().unwrap_or(0),
                ..Gpu::default()
            })
            .collect();
    }

    fn read_sensors(&mut self) {
        let Some(parts) = &mut self.parts else { return };
        parts.refresh(true);
        let mut list: Vec<Sensor> = parts
            .iter()
            .filter_map(|c| {
                let value = c.temperature().filter(|t| t.is_finite() && *t > 0.0)?;
                Some(Sensor { label: c.label().trim().into(), fan: false, value })
            })
            .collect();
        list.sort_by(|a, b| a.label.cmp(&b.label));
        self.sensors = list.into();
    }

    fn scan(&mut self, mono: f64, gap: bool) {
        let kind = ProcessRefreshKind::nothing()
            .with_cpu()
            .with_memory()
            .with_disk_usage()
            .with_gpu_usage()
            .with_gpu_memory()
            .with_user(UpdateKind::OnlyIfNotSet)
            .with_cmd(UpdateKind::OnlyIfNotSet)
            .with_exe(UpdateKind::OnlyIfNotSet)
            .with_cwd(UpdateKind::OnlyIfNotSet);
        self.sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
        let dt = mono - std::mem::replace(&mut self.scanned, mono);
        let span = (!gap && dt > 0.0 && !self.procs.is_empty()).then_some(dt);
        if self.me.is_none() {
            let me = sysinfo::get_current_pid().ok();
            self.me = me.and_then(|p| self.sys.process(p)).and_then(|p| p.user_id().cloned());
        }

        let (all, unknown) = (os::all(), Basic::default());
        let ncpu = self.sys.cpus().len();
        let mut used = HashMap::new();
        let mut texts = HashMap::new();
        let mut apps: BTreeMap<Str, App> = BTreeMap::new();
        let mut procs = Vec::with_capacity(self.sys.processes().len());
        for p in self.sys.processes().values() {
            // PID 0 is the idle loop on Windows and the kernel on macOS. Neither is a process one can look at.
            let Ok(pid) = Pid::try_from(p.pid().as_u32()) else { continue };
            if pid == 0 {
                continue;
            }
            let key = ProcKey { pid, start: p.start_time() };
            // The command line can arrive after the name, so a text without one is made again.
            let text = self.texts.remove(&key).filter(|t| !t.cmd.is_empty() || p.cmd().is_empty());
            let basic = all.get(&pid).unwrap_or(&unknown);
            let text = text.unwrap_or_else(|| describe(&self.sys, p, self.users.as_ref(), &basic.user));
            let look = os::look(pid, key.start);
            // Without the right to open a process, everything about it reads as zero. The list of the system still
            // has the most important numbers.
            let known = p.memory() > 0;
            let (ms, mem) = if known { (p.accumulated_cpu_time(), p.memory()) } else { (basic.cpu_ms, basic.mem) };
            let io = p.disk_usage();
            let io = (io.total_read_bytes, io.total_written_bytes);
            let before = self.used.get(&key);
            let (io_r, io_w) = rates(before.map(|b| &b.1), io, span);
            // `cpu_usage` divides by the time since boot when it sees a process for the second time on Windows.
            let cpu = before.zip(span).map_or(0.0, |(b, dt)| ms.saturating_sub(b.0) as f64 / dt / 10.0);
            used.insert(key, (ms, io));
            let row = Proc {
                key,
                ppid: p.parent().map_or(0, |p| p.as_u32() as Pid),
                user: text.user.clone(),
                name: text.name.clone(),
                cmd: text.cmd.clone(),
                app: text.app.key.clone(),
                state: if look.frozen { b'T' } else { state(p.status()) },
                nice: look.nice,
                threads: look.threads.or(basic.threads).unwrap_or(0),
                cpu: cpu as f32,
                mem,
                io_r,
                io_w,
                io_ok: known,
                gpu: p.gpu_usage().map_or(0.0, pct),
                gpu_mem: p.gpu_memory().unwrap_or(0),
                ..Proc::default()
            };

            let a = apps.entry(text.app.key.clone()).or_insert_with(|| App {
                key: text.app.key.clone(),
                name: text.app.name.clone(),
                kind: text.app.kind,
                io_cov: if known { Cov::Full } else { Cov::None },
                psi: [-1.0; 3],
                frozen: true,
                ..App::default()
            });
            a.n_procs += 1;
            a.cpu += row.cpu;
            a.mem += row.mem;
            (a.io_r, a.io_w) = (a.io_r + io_r, a.io_w + io_w);
            (a.gpu, a.gpu_mem) = ((a.gpu + row.gpu).min(100.0), a.gpu_mem + row.gpu_mem);
            a.frozen &= row.state == b'T';
            if known != (a.io_cov == Cov::Full) {
                a.io_cov = Cov::Partial;
            }
            a.cores = a.cores.max(look.cores.filter(|n| usize::from(*n) < ncpu));
            a.guard = stricter(a.guard, guard(pid, &row.name, p.user_id(), self.me.as_ref()));
            // Agents of macOS serve many apps at once: ending "WebKit.WebContent" would empty every window.
            if cfg!(target_os = "macos") && a.kind == AppKind::System {
                a.guard = stricter(a.guard, Guard::Session);
            }
            procs.push(row);
            texts.insert(key, text);
        }
        (self.used, self.texts) = (used, texts);
        procs.sort_unstable_by_key(|p| p.key.pid);
        let sum: f32 = apps.values().map(|a| a.cpu).sum();
        for a in apps.values_mut() {
            a.power_share = if sum > 0.0 { a.cpu / sum } else { 0.0 };
        }
        self.procs = procs.into();
        self.apps = apps.into_values().collect();
    }
}

/// Every process of an app right now, for actions: the snapshot can be two seconds old.
pub fn members(app: &str) -> Vec<ProcKey> {
    let Ok(mut sys) = System::new() else { return Vec::new() };
    let kind = ProcessRefreshKind::nothing().with_exe(UpdateKind::Always).with_memory();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    sys.processes()
        .values()
        .filter(|p| *app_of(&sys, p).key == *app)
        .filter_map(|p| Some(ProcKey { pid: Pid::try_from(p.pid().as_u32()).ok()?, start: p.start_time() }))
        .collect()
}

/// The start time of a running process, to tell it from a later one with the same PID.
#[cfg(any(test, target_os = "macos"))]
pub fn started(pid: Pid) -> Option<u64> {
    let pid = sysinfo::Pid::from_u32(u32::try_from(pid).ok()?);
    let mut sys = System::new().ok()?;
    sys.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), true, ProcessRefreshKind::nothing());
    sys.process(pid).map(Process::start_time)
}

/// CPU seconds and memory of mach itself.
#[cfg(not(target_os = "linux"))]
pub fn own_use() -> (f64, u64) {
    let (Ok(mut sys), Ok(me)) = (System::new(), sysinfo::get_current_pid()) else { return (0.0, 0) };
    let kind = ProcessRefreshKind::nothing().with_cpu().with_memory();
    sys.refresh_processes_specifics(ProcessesToUpdate::Some(&[me]), true, kind);
    sys.process(me).map_or((0.0, 0), |p| (p.accumulated_cpu_time() as f64 / 1000.0, p.memory()))
}

/// For the tests of the actions: whether the process reads as frozen.
#[cfg(all(test, not(target_os = "linux")))]
pub fn is_stopped(k: ProcKey) -> bool {
    os::look(k.pid, k.start).frozen
}

fn exe(p: &Process) -> String {
    p.exe().map_or(String::new(), |e| e.display().to_string())
}

/// Windows starts these on behalf of a program: its console, its web views, its crash reporter.
const HELPERS: [&str; 4] = ["conhost.exe", "openconsole.exe", "msedgewebview2.exe", "crashpad_handler.exe"];

/// The app of a process. Helpers count as part of the program that started them.
fn app_of(sys: &System, p: &Process) -> AppId {
    let look = |id: u32| {
        let p = sys.process(sysinfo::Pid::from_u32(id))?;
        let helper = HELPERS.contains(&&*p.name().to_string_lossy().to_ascii_lowercase());
        Some((helper, p.parent().map_or(0, |q| q.as_u32()), p.start_time()))
    };
    let p = sys.process(sysinfo::Pid::from_u32(starter(p.pid().as_u32(), look))).unwrap_or(p);
    app_id(&exe(p), &p.name().to_string_lossy())
}

/// Walks up from a helper to the program that started it. `look` tells whether a process is a helper, its parent and
/// its start time.
fn starter(mut pid: u32, look: impl Fn(u32) -> Option<(bool, u32, u64)>) -> u32 {
    // A helper can start helpers of its own. The limit ends a circle of reused PIDs.
    for _ in 0..8 {
        let Some((true, parent, start)) = look(pid) else { break };
        // A parent that started later is another process with the PID of the real one.
        if look(parent).is_none_or(|q| q.2 > start) {
            break;
        }
        pid = parent;
    }
    pid
}

fn describe(sys: &System, p: &Process, users: Option<&Users>, owner: &str) -> Text {
    let name = p.name().to_string_lossy();
    let mut cmd = p.cmd().iter().map(|a| a.to_string_lossy()).collect::<Vec<_>>().join(" ");
    let end = (0..=cmd.len().min(256)).rev().find(|i| cmd.is_char_boundary(*i)).unwrap_or(0);
    cmd.truncate(end);
    let user = p.user_id().and_then(|id| users?.get_user_by_id(id)).map_or(owner, |u| u.name());
    let app = app_of(sys, p);
    Text { name: name.as_ref().into(), cmd: cmd.into(), user: user.into(), app }
}

/// macOS: the outermost `.app` bundle holds the helpers too. Windows: the program file, which is how one program
/// starts all its processes. Anything else is grouped by name.
fn app_id(exe: &str, name: &str) -> AppId {
    let id = |key: String, name: &str, kind| AppId { key: key.into(), name: name.into(), kind };
    if let Some(end) = exe.find(".app/") {
        let bundle = &exe[..end];
        let kind = if exe.starts_with("/System/Library/") { AppKind::System } else { AppKind::Desktop };
        return id(format!("app:{bundle}.app"), bundle.rsplit('/').next().unwrap_or(bundle), kind);
    }
    let lower = exe.to_ascii_lowercase();
    let stem =
        |n: &str| if n.to_ascii_lowercase().ends_with(".exe") { n[..n.len() - 4].to_owned() } else { n.to_owned() };
    if let Some(file) = exe.rsplit('\\').next().filter(|_| exe.contains('\\')) {
        let windows = lower.get(1..).is_some_and(|p| p.starts_with(":\\windows\\"));
        let kind = if windows { AppKind::System } else { AppKind::Desktop };
        // The folder is left out of the key: updaters keep each version of a program in a folder of its own.
        return id(format!("exe:{}", stem(file).to_ascii_lowercase()), &stem(file), kind);
    }
    let system = ["/System/", "/usr/libexec/", "/usr/sbin/", "/sbin/"].iter().any(|p| exe.starts_with(p));
    // Windows hides the path of protected processes, and those are all its own.
    let kind = if system || exe.is_empty() { AppKind::System } else { AppKind::Command };
    let key = if exe.is_empty() && cfg!(windows) { "exe" } else { "cmd" };
    let name = stem(name);
    id(format!("{key}:{}", if key == "exe" { name.to_ascii_lowercase() } else { name.clone() }), &name, kind)
}

/// Processes whose end takes the desktop session, or the whole machine, with it.
const SESSION: [&str; 22] = [
    "applicationframehost",
    "csrss",
    "ctfmon",
    "dwm",
    "explorer",
    "fontdrvhost",
    "lsass",
    "logonui",
    "loginwindow",
    "launchd",
    "registry",
    "runtimebroker",
    "services",
    "shellexperiencehost",
    "sihost",
    "smss",
    "startmenuexperiencehost",
    "svchost",
    "system",
    "taskhostw",
    "wininit",
    "winlogon",
];

fn guard(pid: Pid, name: &str, user: Option<&Uid>, me: Option<&Uid>) -> Guard {
    let name = name.to_ascii_lowercase();
    if u32::try_from(pid).is_ok_and(|p| p == std::process::id()) {
        Guard::Own
    } else if SESSION.contains(&name.trim_end_matches(".exe")) || name == "windowserver" {
        Guard::Session
    } else if user.is_none() || user != me {
        Guard::NoPerm
    } else {
        Guard::Free
    }
}

fn stricter(a: Guard, b: Guard) -> Guard {
    let rank = |g| match g {
        Guard::Free => 0,
        Guard::NoPerm => 1,
        Guard::Session => 2,
        Guard::Own => 3,
    };
    if rank(b) > rank(a) { b } else { a }
}

fn state(s: ProcessStatus) -> u8 {
    match s {
        ProcessStatus::Run => b'R',
        // On macOS sysinfo keeps the state a process had when it was first seen. `os::look` reads the current one.
        ProcessStatus::Stop | ProcessStatus::Tracing if !cfg!(target_os = "macos") => b'T',
        ProcessStatus::Zombie | ProcessStatus::Dead => b'Z',
        ProcessStatus::Idle => b'I',
        ProcessStatus::UninterruptibleDiskSleep => b'D',
        _ => b'S',
    }
}

/// `None`: loopback, not worth a row. The names are those of macOS (`en0`) and Windows (`Wi-Fi`, `vEthernet (WSL)`).
fn net_kind(name: &str) -> Option<NetKind> {
    let n = name.to_ascii_lowercase();
    let any = |list: &[&str]| list.iter().any(|p| n.starts_with(p));
    if n == "lo0" || n.contains("loopback") {
        None
    } else if any(&["utun", "ipsec", "ppp", "gif", "stf", "wg"])
        || ["vpn", "tailscale", "wireguard"].iter().any(|p| n.contains(p))
    {
        Some(NetKind::Tunnel)
    } else if any(&[
        "awdl",
        "llw",
        "bridge",
        "ap1",
        "anpi",
        "vmenet",
        "vmnet",
        "feth",
        "vethernet",
        "local area connection*",
    ]) {
        Some(NetKind::Virt)
    } else {
        Some(NetKind::Phys)
    }
}

fn is_cpu_sensor(label: &str) -> bool {
    let l = label.to_ascii_lowercase();
    l.contains("cpu") || l.contains("soc") || l.contains("tdie") || l.contains("package")
}

fn pct(v: f32) -> f32 {
    if v.is_finite() { v.clamp(0.0, 100.0) } else { 0.0 }
}

/// Bytes per second since the last reading. A counter seen for the first time has no rate yet.
fn rates(prev: Option<&(u64, u64)>, now: (u64, u64), span: Option<f64>) -> (f32, f32) {
    let (Some(prev), Some(dt)) = (prev, span) else { return (0.0, 0.0) };
    let rate = |a: u64, b: u64| (b.saturating_sub(a) as f64 / dt) as f32;
    (rate(prev.0, now.0), rate(prev.1, now.1))
}

/// What sysinfo does not read, one process at a time.
#[derive(Default)]
struct Look {
    nice: i8,
    threads: Option<u32>,
    cores: Option<u16>,
    frozen: bool,
}

/// Numbers of a process that the system tells about everyone's.
#[derive(Clone, Debug, Default, PartialEq)]
struct Basic {
    cpu_ms: u64,
    mem: u64,
    threads: Option<u32>,
    user: Str,
}

/// Lines of PID, KiB of memory, CPU time as minutes, seconds and hundredths, and owner: `1 9120 12:34.56 root`.
#[cfg(any(test, target_os = "macos"))]
fn parse_ps(text: &str) -> HashMap<Pid, Basic> {
    let line = |l: &str| {
        let mut w = l.split_whitespace();
        let (pid, kib) = (w.next()?.parse().ok()?, w.next()?.parse::<u64>().ok()?);
        let secs = w.next()?.split(':').try_fold(0.0, |n, part| Some(n * 60.0 + part.parse::<f64>().ok()?))?;
        let user = w.next().unwrap_or("").into();
        Some((
            pid,
            Basic { cpu_ms: (secs * 1000.0).round() as u64, mem: kib.saturating_mul(1024), user, threads: None },
        ))
    };
    text.lines().filter_map(line).collect()
}

#[cfg(target_os = "macos")]
mod os {
    use super::*;

    /// macOS tells the CPU time and memory of another user's process to root only. `ps` is setuid root.
    pub fn all() -> HashMap<Pid, Basic> {
        let ps = std::process::Command::new("/bin/ps")
            .args(["-A", "-o", "pid=", "-o", "rss=", "-o", "time=", "-o", "user="])
            // The decimal point of the times follows the language.
            .env("LC_ALL", "C")
            .stdin(std::process::Stdio::null())
            .output();
        ps.map_or_else(|_| HashMap::new(), |o| parse_ps(&String::from_utf8_lossy(&o.stdout)))
    }

    pub fn look(pid: Pid, _start: u64) -> Look {
        // SAFETY: getpriority takes integers only, and both structs are all integers, so zeroes are valid. The size
        // passed is that of the buffer.
        let (nice, info, got, frozen) = unsafe {
            let nice = libc::getpriority(libc::PRIO_PROCESS, pid as libc::id_t);
            let mut info: libc::proc_taskinfo = std::mem::zeroed();
            let size = size_of_val(&info) as libc::c_int;
            let got = libc::proc_pidinfo(pid, libc::PROC_PIDTASKINFO, 0, (&raw mut info).cast(), size);
            let mut bsd: libc::proc_bsdinfo = std::mem::zeroed();
            let len = size_of_val(&bsd) as libc::c_int;
            let read = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut bsd).cast(), len);
            (nice, info, got == size, read == len && bsd.pbi_status == libc::SSTOP)
        };
        let threads = got.then(|| info.pti_threadnum.max(0) as u32);
        Look { nice: nice.clamp(-20, 20) as i8, threads, frozen, ..Look::default() }
    }
}

#[cfg(windows)]
mod os {
    use super::*;
    use crate::act::{is_frozen, open, priority};
    use windows_sys::Wdk::System::SystemInformation::{NtQuerySystemInformation, SystemProcessInformation};
    use windows_sys::Win32::Foundation::STATUS_INFO_LENGTH_MISMATCH;
    use windows_sys::Win32::System::Threading::{GetProcessAffinityMask, PROCESS_QUERY_LIMITED_INFORMATION};
    use windows_sys::Win32::System::WindowsProgramming::SYSTEM_PROCESS_INFORMATION;

    /// What Task Manager shows comes from this call, and it needs no rights.
    pub fn all() -> HashMap<Pid, Basic> {
        let mut out = HashMap::new();
        let mut buf = vec![0u64; 1 << 16];
        loop {
            let (mut need, size) = (0u32, (buf.len() * 8) as u32);
            // SAFETY: the size passed is that of the buffer, and `need` is a local.
            let r =
                unsafe { NtQuerySystemInformation(SystemProcessInformation, buf.as_mut_ptr().cast(), size, &mut need) };
            if r == 0 {
                break;
            }
            if r != STATUS_INFO_LENGTH_MISMATCH || buf.len() > 1 << 23 {
                return out;
            }
            // Processes can start before the next try.
            buf.resize(buf.len().max(need as usize / 8) + (1 << 13), 0);
        }
        let mut at = 0;
        while at + size_of::<SYSTEM_PROCESS_INFORMATION>() <= buf.len() * 8 {
            // SAFETY: the whole entry is inside the buffer, and all its fields are integers or pointers, which are
            // copied and not followed.
            let e = unsafe { buf.as_ptr().byte_add(at).cast::<SYSTEM_PROCESS_INFORMATION>().read_unaligned() };
            // The published header hides them: user time at byte 32, kernel time at byte 40, in units of 100 ns.
            let time = |i: usize| e.Reserved1[i..i + 8].iter().rev().fold(0u64, |n, b| n << 8 | u64::from(*b));
            let cpu_ms = time(32).saturating_add(time(40)) / 10_000;
            let basic =
                Basic { cpu_ms, mem: e.WorkingSetSize as u64, threads: Some(e.NumberOfThreads), user: Str::default() };
            out.insert(e.UniqueProcessId as usize as Pid, basic);
            if e.NextEntryOffset == 0 {
                break;
            }
            at += e.NextEntryOffset as usize;
        }
        out
    }

    pub fn look(pid: Pid, start: u64) -> Look {
        let Some(h) = open(pid, PROCESS_QUERY_LIMITED_INFORMATION) else { return Look::default() };
        let (mut own, mut all) = (0usize, 0usize);
        // SAFETY: the handle is open for the length of the call and both pointers are to locals.
        let ok = unsafe { GetProcessAffinityMask(h.0, &mut own, &mut all) } != 0;
        Look {
            nice: priority(&h).unwrap_or(0),
            threads: None,
            cores: (ok && own != all).then(|| own.count_ones() as u16),
            frozen: is_frozen(ProcKey { pid, start }),
        }
    }
}

/// Linux builds this file only for its tests.
#[cfg(not(any(target_os = "macos", windows)))]
mod os {
    use super::*;

    pub fn all() -> HashMap<Pid, Basic> {
        HashMap::new()
    }

    pub fn look(_pid: Pid, _start: u64) -> Look {
        Look::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_by_bundle_and_by_program() {
        let id = |exe: &str, name: &str| {
            let a = app_id(exe, name);
            (a.key.to_string(), a.name.to_string(), a.kind)
        };
        let chrome = "/Applications/Google Chrome.app/Contents";
        let helper =
            "Frameworks/Google Chrome Framework.framework/Helpers/Google Chrome Helper.app/Contents/MacOS/Helper";
        let want = ("app:/Applications/Google Chrome.app".into(), "Google Chrome".into(), AppKind::Desktop);
        assert_eq!(id(&format!("{chrome}/MacOS/Google Chrome"), "Google Chrome"), want);
        assert_eq!(id(&format!("{chrome}/{helper}"), "Helper"), want);
        assert_eq!(id("/System/Library/CoreServices/Dock.app/Contents/MacOS/Dock", "Dock").2, AppKind::System);
        assert_eq!(id("/opt/homebrew/bin/node", "node"), ("cmd:node".into(), "node".into(), AppKind::Command));
        assert_eq!(id("/usr/libexec/trustd", "trustd").2, AppKind::System);

        let code = |v: &str| id(&format!(r"C:\Users\an\AppData\Local\{v}\Code.exe"), "Code.exe");
        assert_eq!(code("1.0"), ("exe:code".into(), "Code".into(), AppKind::Desktop));
        assert_eq!(code("1.0"), code("2.0"));
        assert_eq!(id(r"C:\Windows\System32\svchost.exe", "svchost.exe").2, AppKind::System);
    }

    #[test]
    fn guards_the_session_mach_and_other_users() {
        let ids = if cfg!(windows) { ["S-1-5-21-1-2-3-1001", "S-1-5-18"] } else { ["1000", "0"] };
        let [me, root] = ids.map(|id| id.parse::<Uid>().unwrap());
        let of = |name: &str, user| guard(4000, name, user, Some(&me));
        assert_eq!(of("notepad.exe", Some(&me)), Guard::Free);
        assert_eq!(of("notepad.exe", Some(&root)), Guard::NoPerm);
        assert_eq!(of("notepad.exe", None), Guard::NoPerm);
        assert_eq!(guard(4000, "x", None, None), Guard::NoPerm);
        assert_eq!(of("Explorer.EXE", Some(&me)), Guard::Session);
        assert_eq!(of("WindowServer", Some(&root)), Guard::Session);
        assert_eq!(guard(std::process::id() as Pid, "mach", Some(&me), Some(&me)), Guard::Own);
        assert_eq!(stricter(Guard::Session, Guard::NoPerm), Guard::Session);
    }

    #[test]
    fn network_names_of_both_systems() {
        for (name, kind) in [
            ("lo0", None),
            ("Loopback Pseudo-Interface 1", None),
            ("en0", Some(NetKind::Phys)),
            ("Wi-Fi", Some(NetKind::Phys)),
            ("Ethernet 2", Some(NetKind::Phys)),
            ("utun3", Some(NetKind::Tunnel)),
            ("ProtonVPN", Some(NetKind::Tunnel)),
            ("awdl0", Some(NetKind::Virt)),
            ("vEthernet (WSL)", Some(NetKind::Virt)),
        ] {
            assert_eq!(net_kind(name), kind, "{name}");
        }
    }

    #[test]
    fn rates_need_a_baseline() {
        assert_eq!(rates(None, (100, 100), Some(1.0)), (0.0, 0.0));
        assert_eq!(rates(Some(&(100, 0)), (300, 50), Some(2.0)), (100.0, 25.0));
        assert_eq!(rates(Some(&(100, 0)), (300, 50), None), (0.0, 0.0));
        assert_eq!(rates(Some(&(100, 0)), (0, 0), Some(1.0)), (0.0, 0.0));
    }

    #[test]
    fn reads_the_output_of_ps() {
        let all = parse_ps(
            "    1   9120   0:03.07 root\n  412 104448 125:59.99 _windowserver\n 7 0 1:02:03.50\nps: broken\n",
        );
        let of = |cpu_ms, mem, user: &str| Some(Basic { cpu_ms, mem, threads: None, user: user.into() });
        assert_eq!(all.len(), 3);
        assert_eq!(all.get(&1).cloned(), of(3_070, 9120 << 10, "root"));
        assert_eq!(all.get(&412).cloned(), of(7_559_990, 104_448 << 10, "_windowserver"));
        assert_eq!(all.get(&7).cloned(), of(3_723_500, 0, ""));
    }

    #[test]
    fn helpers_belong_to_who_started_them() {
        // PID: helper, parent, start time.
        let all: HashMap<u32, (bool, u32, u64)> = [
            (10, (false, 1, 5)),
            (11, (true, 10, 6)),
            (12, (true, 11, 7)),
            (20, (true, 99, 6)),
            (30, (true, 31, 6)),
            (31, (false, 1, 9)),
            (40, (true, 41, 6)),
            (41, (true, 40, 6)),
        ]
        .into();
        let of = |pid| starter(pid, |id| all.get(&id).copied());
        assert_eq!([of(10), of(11), of(12)], [10; 3]);
        assert_eq!(of(20), 20, "the parent is gone");
        assert_eq!(of(30), 30, "the PID of the parent was reused");
        assert!([40, 41].contains(&of(40)), "a circle ends");
    }

    /// Runs on every system, Linux included: the same promises the interface relies on.
    #[test]
    fn reads_this_machine() {
        let mut c = Collector::new(Path::new("/"));
        let from = std::time::Instant::now();
        let now = || from.elapsed().as_secs_f64();
        c.tick(now(), 0);
        // A busy thread for the CPU reading.
        while now() < 0.5 {
            std::hint::spin_loop();
        }
        let before = c.tick(now(), 0);
        let s = c.tick(now(), 1);
        assert_eq!(s.seq, before.seq + 1, "the history goes by this number");
        assert!(s.sys.mem.total > 0 && s.sys.mem.anon > 0 && s.sys.mem.avail > 0);
        assert!(!s.sys.cpu.cores.is_empty() && !s.sys.mounts.is_empty());
        assert!(s.procs.windows(2).all(|w| w[0].key.pid < w[1].key.pid));
        assert!(s.apps.windows(2).all(|w| w[0].key < w[1].key));
        let me = s.procs.iter().find(|p| p.key.pid == std::process::id() as Pid).expect("this test is a process");
        assert!(me.mem > 0 && me.io_ok && !me.user.is_empty());
        // The other tests run in this process too, so only the number of cores bounds it.
        let most = 110.0 * s.sys.cpu.cores.len() as f32;
        assert!(me.cpu > 20.0 && me.cpu < most, "{} of {most}", me.cpu);
        if cfg!(not(target_os = "linux")) {
            // This process as the system lists it, and `launchd` or `System`, which nobody else may look into.
            let all = os::all();
            let mine = &all[&me.key.pid];
            assert!(mine.cpu_ms >= 100 && mine.mem.abs_diff(me.mem) < me.mem / 2, "{mine:?}, {}", me.mem);
            let first = if cfg!(windows) { 4 } else { 1 };
            let first = s.procs.iter().find(|p| p.key.pid == first).expect("the first process");
            assert!(first.mem > 0 && all[&first.key.pid].cpu_ms > 0, "{first:?}");
            assert!(cfg!(windows) || &*first.user == "root", "{first:?}");
        }
        let app = s.apps.iter().find(|a| a.key == me.app).expect("every process has an app");
        assert_eq!(app.guard, Guard::Own);
        assert_eq!(started(me.key.pid), Some(me.key.start));
        assert!(members(&app.key).contains(&me.key));
        c.watch(Some(me.key));
        assert!(c.detail().is_some_and(|d| !d.exe.is_empty()));
        c.watch(Some(ProcKey { start: 1, ..me.key }));
        assert!(c.detail().is_none());
    }
}
