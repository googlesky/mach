//! Every type that crosses a module boundary. Each field states its unit; the original contract is
//! docs/PLAN.md section 3.1.

use crate::i18n::Msg;
use std::sync::Arc;
pub type Pid = i32;
pub type Str = Arc<str>; // strings shared between ticks

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct ProcKey {
    pub pid: Pid,
    pub start: u64,
} // start: field 22 of /proc/pid/stat, clock ticks since boot. Unix seconds on Windows and macOS

pub const LINUX: bool = cfg!(target_os = "linux");

/// Whether this system tells the number under this title. The interface leaves out what is not measured, so an empty
/// column never looks like a zero.
pub fn measured(title: &str) -> bool {
    const LINUX_ONLY: [&str; 21] = [
        "Net/s",
        "Swap",
        "Power",
        "CPU wait",
        "RAM wait",
        "Disk wait",
        "Held back",
        "Cgroup",
        "PSS",
        "User",
        "System",
        "I/O wait",
        "Interrupts",
        "Stolen by VM",
        "Throttling",
        "Running",
        "Blocked",
        "Swapped in",
        "Swapped out",
        "Shared (shmem)",
        "Kernel and other",
    ];
    let missing = if cfg!(windows) {
        // Windows counts its file cache as free memory.
        title.starts_with("Load, ") || title == "File cache"
    } else {
        // macOS tells the threads of the user's own processes only.
        matches!(title, "CPU limit" | "Thread count")
    };
    LINUX || !(missing || LINUX_ONLY.contains(&title))
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub seq: u64,  // goes up by 1 per snapshot
    pub wall: i64, // Unix seconds
    pub dt: f32,   // real seconds since the previous snapshot
    pub gap: bool, // dt > 3 (machine asleep, thread stalled): every rate in this tick is 0
    pub sys: Sys,
    pub procs: Arc<[Proc]>, // live snapshot: every process, sorted by pid. History: top-K
    pub apps: Arc<[App]>,   // live snapshot: every app, sorted by key. History: top-K
    pub rest: Rest,         // what was cut from the history copy. Live snapshot: all 0
    pub verdict: Verdict,
}
#[derive(Clone, Debug, Default)]
pub struct Rest {
    pub procs: u32,
    pub apps: u32,
    pub cpu: f32,
    pub mem: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Sys {
    pub uptime: f64, // seconds
    pub load: [f32; 3],
    pub cpu: Cpu,
    pub mem: Mem,
    pub psi: Pressure,
    pub disks: Vec<Disk>,
    pub mounts: Arc<[Mount]>,
    pub nets: Vec<Net>,
    pub gpus: Vec<Gpu>,
    pub sensors: Arc<[Sensor]>,
    pub bat: Option<Battery>,
    pub power: Power,
    pub n_procs: u32,
    pub n_threads: u32,
    pub cov: Coverage,
    /// Short name of the running sched_ext scheduler. It replaces the kernel's scheduler, so `cpu.max` may be ignored.
    pub sched_ext: Option<Str>,
}

impl Sys {
    /// Total (read, write) over the disks. Stacked devices are skipped: their bytes are already on the member disks.
    pub fn disk_io(&self) -> (f32, f32) {
        let real = self.disks.iter().filter(|d| !STACKED.iter().any(|p| d.name.starts_with(p)));
        let ok = |v: f32| if v.is_finite() { v } else { 0.0 };
        real.fold((0.0, 0.0), |a, d| (a.0 + ok(d.read), a.1 + ok(d.write)))
    }
}

/// Software RAID and bcache.
pub const STACKED: [&str; 2] = ["md", "bcache"];
#[derive(Clone, Debug, Default)]
pub struct Cpu {
    pub model: Str,
    pub total: f32, // % averaged over all cores, 100 = every core busy
    pub user: f32,
    pub system: f32,
    pub iowait: f32,
    pub irq: f32,
    pub steal: f32,            // same scale as total
    pub cores: Vec<Core>,      // index = logical CPU number
    pub pkg_temp: Option<f32>, // °C
    pub throttle_ms: f32,      // ms of thermal throttling per second, 5 second moving average
    pub running: u32,
    pub blocked: u32, // procs_running, procs_blocked
}
#[derive(Clone, Debug, Default)]
pub struct Core {
    pub busy: f32,
    pub mhz: u16,
    pub temp: Option<i8>,
    pub kind: CoreKind,
    pub throttled: bool,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum CoreKind {
    #[default]
    Plain,
    P,
    E,
}
#[derive(Clone, Debug, Default)]
pub struct Mem {
    pub total: u64,
    pub avail: u64,
    pub free: u64,
    pub cached: u64,
    pub anon: u64,
    pub shmem: u64,
    pub dirty: u64,
    pub swap_total: u64,
    pub swap_used: u64,
    pub zram: Option<Zram>,
    pub swap_in: f32,
    pub swap_out: f32,
    pub swap_disk: f32,     // the part of swap_in + swap_out that goes to a real disk, not zram
    pub oom_60s: u32,       // processes the kernel killed because the whole machine ran out of RAM, in the last 60 s
    pub oom_limit_60s: u32, // same, but because a cgroup hit its own RAM limit
}
#[derive(Clone, Debug, Default)]
pub struct Zram {
    pub orig: u64,
    pub compr: u64,
    pub used: u64,
}
#[derive(Clone, Debug, Default)]
pub struct Psi {
    pub some10: f32,
    pub full10: f32,
    pub some: f32,
    pub full: f32,
} // %. *10: the kernel's avg10. No suffix: Δtotal/dt of this tick
#[derive(Clone, Debug, Default)]
pub struct Pressure {
    pub cpu: Psi,
    pub mem: Psi,
    pub io: Psi,
    pub irq_full10: f32,
    pub ok: bool,
} // ok=false: PSI could not be read
#[derive(Clone, Debug, Default)]
pub struct Disk {
    pub name: Str,
    pub read: f32,
    pub write: f32,
    pub busy: f32,
    pub temp: Option<f32>,
}
#[derive(Clone, Debug, Default)]
pub struct Mount {
    pub dev: Str,
    pub at: Str,
    pub fs: Str,
    pub total: u64,
    pub used: u64,
}
#[derive(Clone, Debug, Default)]
pub struct Net {
    pub name: Str,
    pub kind: NetKind,
    pub links: u16,
    pub rx: f32,
    pub tx: f32,
    pub up: bool,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum NetKind {
    #[default]
    Phys,
    Tunnel,
    Virt,
} // Virt: one row that merges every veth*, podman*, br-*, docker*, virbr*; links = number of links
#[derive(Clone, Debug, Default)]
pub struct Gpu {
    pub name: Str,
    pub nvidia: bool,
    pub util: f32,
    pub mem_used: u64,
    pub mem_total: u64,
    pub temp: Option<f32>,
    pub watts: Option<f32>,
    pub mhz: Option<u16>,
    /// The card is runtime suspended: it is not queried so it stays
    /// asleep, only the name and the known total VRAM remain. Outside Linux: the system gave no load.
    pub asleep: bool,
}
#[derive(Clone, Debug, Default)]
pub struct Sensor {
    pub label: Str,
    pub fan: bool,
    pub value: f32,
} // fan=false: °C. fan=true: RPM
#[derive(Clone, Debug, Default)]
pub struct Battery {
    pub status: BatStatus,
    pub pct: f32,
    pub watts: Option<f32>,
    pub health: Option<f32>,
    pub eta_min: Option<f32>,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum BatStatus {
    #[default]
    Unknown,
    Charging,
    Discharging,
    NotCharging,
    Full,
}
#[derive(Clone, Debug, Default)]
pub struct Power {
    pub src: PowerSrc,
    pub watts: Option<f32>,
    pub floor: Option<f32>,
} // floor: the lowest level in 10 minutes
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum PowerSrc {
    #[default]
    None,
    Rapl,
    Battery,
}
#[derive(Clone, Debug, Default)]
pub struct Coverage {
    pub io_procs: (u32, u32), // (processes whose /proc/pid/io is readable, total)
    pub io_bytes: f32,        // 0..1: I/O attributed to apps over the diskstats total
    pub net_bytes: f32,       // 0..1: bytes TCP can see over the total of the physical cards
}

#[derive(Clone, Debug, Default)]
pub struct Proc {
    pub key: ProcKey,
    pub ppid: Pid,
    pub uid: u32,
    pub user: Str,
    pub name: Str, // comm
    pub cmd: Str,  // cmdline, NULs turned into spaces, cut at 256 bytes. Empty for kernel threads
    pub app: Str,  // App.key
    pub state: u8, // one of R S D Z T I
    pub nice: i8,
    pub threads: u32,
    pub last_cpu: u16, // field 39: the core the main thread last ran on
    pub cpu: f32,      // % of ONE core, 100 = a whole core
    pub mem: u64,      // RssAnon = (resident − shared) × page, from statm. Without shmem and file pages
    pub io_r: f32,
    pub io_w: f32,
    pub io_ok: bool, // io_ok=false: could not be read, shown as a dash
    pub net_rx: f32,
    pub net_tx: f32,
    pub net_ok: bool, // TCP. net_ok is only true for processes of the same uid
    pub gpu: f32,
    pub gpu_mem: u64,
}
#[derive(Clone, Debug, Default)]
pub struct App {
    pub key: Str,
    pub name: Str,
    pub kind: AppKind,
    pub units: Arc<[Unit]>, // empty for Kernel and Other
    pub n_procs: u32,
    pub cpu: f32,  // % of one core: ΣΔusage_usec of cpu.stat, Σ Proc.cpu if that is missing
    pub mem: u64,  // Σ Proc.mem
    pub swap: u64, // Σ memory.swap.current, 0 when it cannot be read
    pub io_r: f32,
    pub io_w: f32,
    pub io_cov: Cov,
    pub net_rx: f32,
    pub net_tx: f32,
    pub gpu: f32,
    pub gpu_mem: u64,
    pub power_share: f32,   // 0..1 share of the power
    pub watts: Option<f32>, // None when there is no measurement source
    pub psi: [f32; 3],      // "some" avg10 of cpu, memory, io. Max over the units. −1: not read yet
    pub throttled: f32,     // % of the time throttled by CPUQuota
    pub quota: Option<f32>, // % of one core if cpu.max sets a limit
    pub cores: Option<u16>, // number of CPUs it may run on, None when it may use the whole machine
    pub frozen: bool,
    pub guard: Guard,
}
#[derive(Clone, Debug, Default)]
pub struct Unit {
    pub name: Str, // the VERBATIM name, \x2d still in it, passed straight to systemctl
    pub cg: Str,   // cgroup path from the root, starting with '/'
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum AppKind {
    #[default]
    Other,
    Desktop,
    Service,
    Command,
    Container,
    Session,
    System,
    Kernel,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Guard {
    #[default]
    Free,
    Session,
    Own,
    NoPerm,
} // only Free ones may be limited, frozen or ended
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Cov {
    #[default]
    None,
    Partial,
    Full,
}

#[derive(Clone, Debug, Default)]
pub struct Verdict {
    pub level: Level,
    pub cause: Cause,
    pub line: Msg,
    pub detail: Vec<Msg>, // the clauses, shown joined by spaces
    pub focus: Option<Str>,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Level {
    #[default]
    Ok,
    Note,
    Warn,
    Crit,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Cause {
    #[default]
    Warmup,
    Fine,
    Oom,
    Memory,
    Thermal,
    Io,
    Cpu,
    Quota,
    Swap,
    Gpu,
    Irq,
    Leak,
}

#[derive(Clone, Debug, Default)]
pub struct Detail {
    // collected only for the process whose details pane is open
    pub key: ProcKey,
    pub exe: String,
    pub cwd: String,
    pub cgroup: String,
    pub fds: u32,
    pub vm_swap: u64,
    pub pss: u64,
    pub read_total: u64,
    pub write_total: u64,
    pub started_wall: i64,
}
