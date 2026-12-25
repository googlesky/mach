# Design of mach

`mach` (the binary and the crate) is a Linux system monitor with a graphical interface, written in Rust. This file records the design: types, function signatures, data sources, diagnosis rules, visuals, how to test and measure. The code uses egui 0.38.1, whose API differs from older versions: when unsure about something, read the source in `~/.cargo/registry/src/*/`.

## 1. Goals and scope

Do everything btop does: total CPU, each core, frequency, temperature, fans, RAM, swap, zram, disks (capacity and I/O), network, NVIDIA and Intel GPUs, battery, uptime, load, the process table (sort, tree, filter, details, TERM, KILL, renice).

Add eleven new features. (1) Strata: a core × time heatmap, one layer per settling beat, which is the main visual and the rewind bar. (2) Rewind: pick a past moment and every panel draws the state at that moment. (3) Diagnose "why is the machine slow" in one sentence. (4) Group processes by app, based on systemd and podman cgroups. (5) Actions on apps: limit CPU, freeze, unfreeze, end. (6) Hunt RAM leaks with linear regression and predict when RAM runs out. (7) Compare two moments A and B. (8) Network per app and per process, TCP only. (9) Estimate power per app. (10) A query-style filter box: `cpu>10 ram>500M user:root name`. (11) The settling beat: the signature animation driven by real data, pouring into the strata (section 7.6).

Constraints: Linux only, cgroup v2, stable Rust 1.100.1, edition 2024, eframe/egui 0.38.1, the wgpu renderer. No sudo, no setcap. Where permission is missing, hide the thing or state the coverage. The only dependencies are `eframe` and `libc`, plus `egui_kittest` for dev. The interface is in English by default and can be switched to another language (section 10).

Out of scope: cgroup v1, a config file, saving history to disk, UDP and QUIC per process, I/O per app for user units (their cgroups are not delegated `io`), container names via `podman ps`.

Targets, measured as in section 8.1 on the target machine (32 cores, about 1,250 processes):

| State | CPU of `mach` (% of one core, 60-second average) |
|---|---|
| `mach --headless 60` (collection only) | ≤ 2.5 |
| Window minimised or covered | ≤ 3 |
| Window visible, not focused (1 frame per second) | ≤ 4 |
| Window focused, with the settling beat | ≤ 7 |

Memory: RssAnon ≤ 80 MB after one hour of running (an empty window already takes 35 MB of RssAnon and 145 MB of RSS, mostly the graphics driver). History ≤ 32 MiB, with a test (section 3.3).

Measured on 25 December 2026: headless 1.31%, minimised 1.18%, covered 1.35%, unfocused 1.45%, focused 3.38%. RssAnon was 85 MB after 64 minutes, MISSING the target by 5 MB; 22 MB of it is NVML. `dlclose` gives 20 MB back, but the library leaks one eventfd on every load, so it just stays open. No leak: `memory_is_flat_once_history_is_full` runs through three times the history capacity and RAM stays put from the moment the history is full.

## 2. Architecture

Three layers: `collect` reads the machine and emits a `Snapshot`, `history` holds the ring buffer, `ui` draws from exactly one `&Snapshot`. Rewinding means changing which snapshot is drawn; no panel reads from the machine directly.

| File | Responsibility | Uses |
|---|---|---|
| `src/main.rs` | Command-line arguments, `NativeOptions`, the collector thread and its clock, `--headless` mode | every module |
| `src/model.rs` | Every type that crosses a module boundary (section 3.1) | std |
| `src/theme.rs` | Colours, ramp, fonts, text sizes, number formatting | egui, libc |
| `src/collect.rs` | `Collector`: reads `/proc` and `/sys` on three ticks, computes deltas, groups apps | model, apps, gpu, net, libc |
| `src/procs.rs` | Process scan, process details (split from `collect.rs` so it does not grow too long) | model, apps, libc |
| `src/units.rs` | Numbers per cgroup, main command, grouping processes into apps | model, apps, procs |
| `src/machine.rs` | The Machine tab | model, history, theme, tables, ui |
| `src/tables.rs` | The Processes table, details pane, confirmation dialog. The Apps table is in `tables/apptab.rs` | model, query, act, theme, ui |
| `src/fake.rs` | Fake history, test builds only | model |
| `src/apps.rs` | cgroup → app (key, name, kind), protection rules | model |
| `src/gpu.rs` | NVML through `dlopen`, i915 through sysfs and fdinfo | model, libc |
| `src/net.rs` | sock_diag: TCP bytes per socket | libc |
| `src/history.rs` | Ring buffer, top-K trimming, heatmap matrix, RAM leak regression, A/B comparison | model |
| `src/diagnose.rs` | Diagnosis rules → `Verdict` | model, theme |
| `src/query.rs` | Parsing and matching the filter box | model |
| `src/act.rs` | `Action`, `Sig` and the protection messages. `act/linux.rs`: signals, renice, `systemctl --user`. `act/portable.rs`: the same for Windows and macOS | model, apps, libc |
| `src/portable.rs` | The collector for Windows and macOS, same interface as `collect.rs` (section 11) | model, act, sysinfo |
| `src/strata.rs` | The history column on the left: core heatmap, five resource tracks, surface strip, cursor. `strata/marks.rs` draws events and marks, `strata/pulse.rs` the settling beat | model, history, theme |
| `src/compare.rs` | The Compare tab | model, history, theme, ui |
| `src/i18n.rs` | Languages, `.po` files, messages that are translated when drawn (section 10) | std |
| `src/ui.rs` | `Mach: eframe::App`, verdict strip, four tabs, tables, details pane, confirmation dialog | the modules above |

There is no `lib.rs`. Unit tests live in each file. The kittest snapshot tests are in `strata/tests.rs` and `ui.rs`, with pictures in `tests/snapshots/`.

Threads and shared state (when the window is covered, `present` can stall the UI thread, and an unbounded channel would pile up hundreds of MB of snapshots per hour and break the history. So the collector thread writes into the history itself):

```
thread "collect"  --short lock, push-->  Arc<Mutex<Shared>>  <--lock while drawing--  UI thread
thread "act" (spawned per action, ends by itself)  --Result<(), String> over mpsc-->  UI thread
```

- The `collect` thread runs on `Instant` deadlines 1 second apart. If a tick takes longer than 1 second, the missed deadlines are dropped instead of queued. `tick()` runs outside the lock. Then it locks `Shared`, does `s.verdict = diagnose(&s, hist.leak())`, `hist.push(s)`, writes `detail`, reads `watch`, releases the lock and calls `wake()`.
- `wake` is `ctx.request_repaint_after(1 ms)`, not `request_repaint()`: measurement showed that `request_repaint()` produces 2 frames per call.
- `Mach::draw` locks `Shared` once, picks `let snap = sel.cursor.and_then(|q| hist.at_seq(q)).or(hist.live())` and then draws everything from `snap`. The lock is not held outside `draw`.
- An action runs `act::run` on its own thread because `systemctl` can be slow. The result appears as a notice line at the foot of the details pane.

## 3. Type and function contracts

### 3.1 `model.rs`

Every struct derives `Clone, Debug, Default`. Enums without data also derive `Copy, PartialEq, Eq`, and the first variant is the default. `Action` derives only `Debug`. A rate is the average over the interval between two reads of that same number (section 4). Bytes are `u64`, rates are `f32` bytes/second, percentages are `f32` on a 0..100 scale.

```rust
use std::sync::Arc;
pub type Pid = i32;
pub type Str = Arc<str>;                 // strings shared between ticks
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct ProcKey { pub pid: Pid, pub start: u64 }  // start: field 22 of /proc/pid/stat, clock ticks since boot
pub struct Snapshot {
    pub seq: u64,             // grows by 1 per snapshot
    pub wall: i64,            // Unix seconds
    pub dt: f32,              // real seconds since the previous snapshot
    pub gap: bool,            // dt > 3 (machine asleep, thread stalled): every rate in this tick is 0
    pub sys: Sys,
    pub procs: Arc<[Proc]>,   // live snapshot: every process, sorted by pid. History copy: top-K
    pub apps: Arc<[App]>,     // live snapshot: every app, sorted by key. History copy: top-K
    pub rest: Rest,           // what was trimmed from the history copy. Live snapshot: all 0
    pub verdict: Verdict,
}
pub struct Rest { pub procs: u32, pub apps: u32, pub cpu: f32, pub mem: u64 }
pub struct Sys {
    pub uptime: f64,          // seconds
    pub load: [f32; 3],
    pub cpu: Cpu, pub mem: Mem, pub psi: Pressure,
    pub disks: Vec<Disk>, pub mounts: Arc<[Mount]>, pub nets: Vec<Net>,
    pub gpus: Vec<Gpu>, pub sensors: Arc<[Sensor]>,
    pub bat: Option<Battery>, pub power: Power,
    pub n_procs: u32, pub n_threads: u32,
    pub cov: Coverage,
    pub sched_ext: Option<Str>,  // the running sched_ext scheduler: it may ignore cpu.max
}
pub struct Cpu {
    pub model: Str,
    pub total: f32,           // average % over all cores, 100 = every core busy
    pub user: f32, pub system: f32, pub iowait: f32, pub irq: f32, pub steal: f32,  // same scale as total
    pub cores: Vec<Core>,     // index = logical CPU number
    pub pkg_temp: Option<f32>,          // °C
    pub throttle_ms: f32,     // ms of thermal throttling per second, 5-second moving average
    pub running: u32, pub blocked: u32, // procs_running, procs_blocked
}
pub struct Core { pub busy: f32, pub mhz: u16, pub temp: Option<i8>, pub kind: CoreKind, pub throttled: bool }
pub enum CoreKind { Plain, P, E }
pub struct Mem {
    pub total: u64, pub avail: u64, pub free: u64, pub cached: u64, pub anon: u64, pub shmem: u64, pub dirty: u64,
    pub swap_total: u64, pub swap_used: u64,
    pub zram: Option<Zram>,
    pub swap_in: f32, pub swap_out: f32,
    pub swap_disk: f32,       // the part of swap that goes to a real disk, not zram
    pub oom_60s: u32,         // processes killed because the whole machine ran out of RAM, last 60 seconds
    pub oom_limit_60s: u32,   // as above, because a cgroup hit its own RAM limit
}
pub struct Zram { pub orig: u64, pub compr: u64, pub used: u64 }
pub struct Psi { pub some10: f32, pub full10: f32, pub some: f32, pub full: f32 }  // %. *10: the kernel's avg10. No suffix: this tick's Δtotal/dt
pub struct Pressure { pub cpu: Psi, pub mem: Psi, pub io: Psi, pub irq_full10: f32, pub ok: bool }  // ok=false: PSI cannot be read
pub struct Disk { pub name: Str, pub read: f32, pub write: f32, pub busy: f32, pub temp: Option<f32> }
pub struct Mount { pub dev: Str, pub at: Str, pub fs: Str, pub total: u64, pub used: u64 }
pub struct Net { pub name: Str, pub kind: NetKind, pub links: u16, pub rx: f32, pub tx: f32, pub up: bool }
pub enum NetKind { Phys, Tunnel, Virt }   // Virt: one row merging all veth*, podman*, br-*, docker*, virbr*; links = number of links
pub struct Gpu { pub name: Str, pub nvidia: bool, pub util: f32, pub mem_used: u64, pub mem_total: u64,
                 pub temp: Option<f32>, pub watts: Option<f32>, pub mhz: Option<u16>,
                 pub asleep: bool }  // runtime suspended: not queried, only the name and total VRAM are known
pub struct Sensor { pub label: Str, pub fan: bool, pub value: f32 }   // fan=false: °C. fan=true: rpm
pub struct Battery { pub status: BatStatus, pub pct: f32, pub watts: Option<f32>, pub health: Option<f32>, pub eta_min: Option<f32> }
pub enum BatStatus { Unknown, Charging, Discharging, NotCharging, Full }
pub struct Power { pub src: PowerSrc, pub watts: Option<f32>, pub floor: Option<f32> }  // floor: the lowest level in 10 minutes
pub enum PowerSrc { None, Rapl, Battery }
pub struct Coverage {
    pub io_procs: (u32, u32), // (processes whose /proc/pid/io is readable, total)
    pub io_bytes: f32,        // 0..1: I/O credited to apps against the diskstats total
    pub net_bytes: f32,       // 0..1: TCP bytes seen against the total of the physical cards
}
pub struct Proc {
    pub key: ProcKey, pub ppid: Pid, pub uid: u32, pub user: Str,
    pub name: Str,            // comm
    pub cmd: Str,             // cmdline, NULs turned into spaces, cut at 256 bytes. Empty for kernel threads
    pub app: Str,             // App.key
    pub state: u8,            // the character R S D Z T I
    pub nice: i8, pub threads: u32,
    pub last_cpu: u16,        // field 39: the core the main thread last ran on
    pub cpu: f32,             // % of ONE core, 100 = one full core
    pub mem: u64,             // RssAnon = (resident − shared) × page, from statm
    pub rss: u64,
    pub io_r: f32, pub io_w: f32, pub io_ok: bool,   // io_ok=false: unreadable, shown as a dash
    pub net_rx: f32, pub net_tx: f32, pub net_ok: bool,  // TCP. net_ok is true only for processes of the same uid
    pub gpu: f32, pub gpu_mem: u64,
}
pub struct App {
    pub key: Str, pub name: Str, pub kind: AppKind,
    pub units: Arc<[Unit]>,   // empty for Kernel and Other
    pub n_procs: u32,
    pub cpu: f32,             // % of one core: ΣΔusage_usec of cpu.stat, Σ Proc.cpu where that is missing
    pub mem: u64,             // Σ Proc.mem
    pub swap: u64,            // Σ memory.swap.current, 0 when unreadable
    pub io_r: f32, pub io_w: f32, pub io_cov: Cov,
    pub net_rx: f32, pub net_tx: f32,
    pub gpu: f32, pub gpu_mem: u64,
    pub power_share: f32,     // 0..1 share of the power
    pub watts: Option<f32>,   // None when there is no power source to measure
    pub psi: [f32; 3],        // "some" avg10 of cpu, memory, io. Max over the units. −1: not read yet
    pub throttled: f32,       // % of time held back by CPUQuota
    pub quota: Option<f32>,   // % of one core if cpu.max sets a limit
    pub cores: Option<u16>,   // number of CPUs it may run on, None when it may use the whole machine
    pub frozen: bool,
    pub guard: Guard,
}
pub struct Unit { pub name: Str, pub cg: Str }   // name: the unit name VERBATIM, \x2d included, passed straight to systemctl. cg: path from the root, starting with '/'
pub enum AppKind { Other, Desktop, Service, Command, Container, Session, System, Kernel }
pub enum Guard { Free, Session, Own, NoPerm }    // only Free may be limited, frozen or ended
pub enum Cov { None, Partial, Full }
pub struct Verdict { pub level: Level, pub cause: Cause, pub line: Msg, pub detail: Vec<Msg>, pub focus: Option<Str> }
pub enum Level { Ok, Note, Warn, Crit }
pub enum Cause { Warmup, Fine, Oom, Memory, Thermal, Io, Cpu, Quota, Swap, Gpu, Irq, Leak }
pub struct Detail {           // collected only for the process whose details pane is open
    pub key: ProcKey, pub exe: String, pub cwd: String, pub cgroup: String,
    pub fds: u32, pub vm_swap: u64, pub pss: u64, pub read_total: u64, pub write_total: u64, pub started_wall: i64,
}
```

### 3.2 Public functions of each module

```rust
// collect.rs
pub struct Collector { /* previous tick's counters, caches by ProcKey and by unit */ }
impl Collector {
    pub fn new(root: &Path) -> Self;          // "/" for real runs, "tests/fixture" in tests. Every path is joined onto root
    pub fn tick(&mut self, mono: f64, wall: i64) -> Snapshot;   // verdict left at its default
    pub fn watch(&mut self, key: Option<ProcKey>);
    pub fn detail(&self) -> Option<Detail>;
}
pub fn spawn(root: PathBuf, shared: Arc<Mutex<Shared>>, wake: impl Fn() + Send + 'static);
pub struct PidStat { pub comm: String, pub state: u8, pub ppid: Pid, pub utime: u64, pub stime: u64,   // utime, stime: clock ticks
                     pub nice: i8, pub threads: u32, pub start: u64, pub last_cpu: u16 }
pub struct PsiRaw { pub avg10: f32, pub total_us: u64 }
pub fn parse_pid_stat(s: &str) -> Option<PidStat>;   // splits at the LAST ')', comm may contain ')' and spaces
pub fn parse_psi(s: &str) -> (PsiRaw, PsiRaw);       // (some, full). A missing line is 0 (irq has only full)
pub fn read_num<T: FromStr>(p: &Path) -> Option<T>;  // every error (ENOENT, EACCES, ENODEV, parse) becomes None
// apps.rs: pure, no I/O except Namer
pub struct AppId { pub key: String, pub name: String, pub kind: AppKind, pub unit: Option<Unit>, pub by_command: bool }
pub fn classify(cg: &str, pid: Pid, ppid: Pid) -> AppId;
pub fn unescape(s: &str) -> String;                  // "\x2d" becomes "-"
pub fn guard(key: &str, unit: &Unit, own_cg: &str, uid: u32) -> Guard;
pub struct Namer { /* cache */ }
impl Namer { pub fn new(xdg_dirs: Vec<PathBuf>) -> Self; pub fn desktop(&mut self, id: &str) -> Option<String>; }
// gpu.rs
pub struct GpuProc { pub pid: Pid, pub util: f32, pub mem: u64 }
pub struct Nvml { /* dlopen handle, function pointers */ }
impl Nvml { pub fn open() -> Option<Self>; pub fn sample(&mut self) -> Vec<(Gpu, Vec<GpuProc>)>; }
pub fn i915(root: &Path, card: &str, prev_rc6_ms: &mut Option<u64>, dt: f32) -> Option<Gpu>;
pub fn parse_fdinfo(s: &str) -> Option<(u32, u64)>;  // (drm-client-id, Σ drm-engine-* in ns)
// net.rs
pub struct Sock { pub ino: u32, pub uid: u32, pub cgroup: u64, pub rx: u64, pub tx: u64, pub local: bool }  // rx: bytes_received, tx: bytes_acked, local: never leaves this machine
pub fn tcp_socks() -> io::Result<Vec<Sock>>;         // AF_INET and AF_INET6, every state except LISTEN
pub fn parse_diag(buf: &[u8], out: &mut Vec<Sock>);  // pure, tested with recorded byte arrays
// history.rs
pub const CAP: usize = 3600; pub const PROC_K: usize = 48; pub const CPU_K: usize = 12;   // CAP: number of snapshots, about 1 hour
pub const LEAK_EVERY: u64 = 10; pub const LEAK_CAP: usize = 360;   // one RAM leak sample every 10 snapshots, 360 samples kept per app
pub struct History { /* VecDeque<Snapshot>, live: Option<Snapshot>, leak: HashMap<Str, VecDeque<f32>> */ }
impl History {
    pub fn new() -> Self;
    pub fn push(&mut self, s: Snapshot);                   // keeps s as the live snapshot, stores the top-K trimmed copy
    pub fn live(&self) -> Option<&Snapshot>;
    pub fn len(&self) -> usize;
    pub fn get(&self, back: usize) -> Option<&Snapshot>;   // back=0: the newest history copy
    pub fn at_seq(&self, seq: u64) -> Option<&Snapshot>;
    pub fn core_rows(&self, back0: usize, rows: usize, per_row: usize, out: &mut Vec<u8>) -> usize;
        // out = rows × ncpu cells, cell = max busy over per_row snapshots, scale 0..=255. 255 is reserved for gap. Returns ncpu
    pub fn series(&self, f: impl Fn(&Snapshot) -> f32, back0: usize, rows: usize, per_row: usize, out: &mut Vec<f32>);
    pub fn events(&self) -> Vec<(u64, Level, Cause)>;      // seq of the snapshots whose cause differs from the previous one
    pub fn leak(&self) -> Option<&Leak>;                   // recomputed every LEAK_EVERY snapshots
    pub fn bytes(&self) -> usize;                          // test builds only, estimated from size_of and the slice lengths
}
pub struct Shared { pub hist: History, pub watch: Option<ProcKey>, pub detail: Option<Detail> }   // derive Default
pub struct Leak { pub app: Str, pub name: Str, pub rate: f32 /* bytes/second */, pub r2: f32, pub window_s: f32, pub eta_s: Option<f32> }
pub fn linreg(ys: &[f32], dx: f32) -> (f32, f32);          // (slope per unit of x, r²)
pub fn top_k(s: &Snapshot) -> Snapshot;
// src/fake.rs (test builds only): pub fn fake(n: usize) -> History;  fake history shared by every snapshot test, needs n ≥ 300
pub struct DiffRow { pub name: Str, pub metric: Metric, pub a: Option<f32>, pub b: Option<f32> }  // None: outside the top-K at that moment
pub enum Metric { Cpu, Mem, Io, Net, Gpu }
pub fn diff(a: &Snapshot, b: &Snapshot) -> Vec<DiffRow>;   // system first, then apps by |b−a|, descending
// diagnose.rs
pub fn diagnose(s: &Snapshot, leak: Option<&Leak>) -> Verdict;   // pure
// query.rs
pub struct Query { /* the parsed conditions */ pub bad: Vec<String> }  // bad: tokens with bad syntax, painted in danger in the filter box
pub fn parse(s: &str) -> Query;
impl Query { pub fn hit_proc(&self, p: &Proc, app_name: &str) -> bool; pub fn hit_app(&self, a: &App) -> bool; }
// act.rs
pub enum Sig { Term, Kill, Stop, Cont }
pub enum Action { Signal(ProcKey, Sig), Renice(ProcKey, i8), Quota(App, Option<u32>), Cores(App, u32), Freeze(App, bool), End(App) }
pub fn run(a: &Action) -> Result<(), String>;   // the error is a sentence in the language in use. Reads /proc/self/cgroup itself and calls apps::guard again for every unit, without trusting App.guard
// theme.rs
pub fn canvas() -> Color32;                     // and panel, rule, muted, primary, accent, danger, caution: from the palette in use
pub fn dark() -> bool; pub fn set_dark(on: bool);   // a global, in tests one value per thread like i18n
pub fn restyle(ctx: &egui::Context);            // call after set_dark while the app is running
pub fn veil() -> Color32;                       // the veil behind a dialog
pub fn install(ctx: &egui::Context);            // fonts and Style, shared by the real app and kittest
pub fn ramp(v: f32) -> Color32;                 // v in 0..=1, looked up in a 256-entry LUT
pub enum Face { Text, Strong, Display, Num, NumStrong }
pub fn rich(s: impl Into<String>, face: Face, size: f32, color: Color32) -> egui::RichText;
pub fn job(s: &str, face: Face, size: f32, color: Color32) -> egui::text::LayoutJob;   // for painter.layout_job
pub fn bytes(b: u64) -> String;   // "18.4 GiB", "512 MiB", "0"
pub fn rate(bps: f32) -> String;  // "3.2 MiB/s"
pub fn pct(v: f32) -> String;     // "3.4%" below 10, "12%" from 10 up
pub fn count(n: u64) -> String;   // "1,272"
pub fn dur(secs: f64) -> String;  // "42 s", "17 min", "3 h 05 min"
pub fn clock(wall: i64) -> String;// "22:14:07" local time, through libc::localtime_r
#[cfg(test)] pub mod testkit { pub fn harness(size: [f32; 2], ppp: f32) -> egui_kittest::HarnessBuilder<()>; }  // the iGPU adapter is pinned, calls install
// strata.rs
pub struct Sel { pub cursor: Option<u64>, pub a: Option<u64>, pub b: Option<u64> }  // seq. cursor=None: live
pub struct Strata { /* texture, zoom level, scroll position, settling beat timestamps */ }
impl Strata { pub fn show(&mut self, ui: &mut egui::Ui, hist: &History, sel: &mut Sel) -> Option<Res>; }  // Some: a resource in the column header was just clicked
pub fn cells_to_image(cells: &[u8], ncpu: usize, rows: usize) -> egui::ColorImage;   // pure
// ui.rs
pub struct Mach { /* Arc<Mutex<Shared>>, Sel, Strata, tab, filter box, selection */ }
impl Mach { pub fn new(cc: &eframe::CreationContext<'_>, shared: Arc<Mutex<Shared>>, stat: bool) -> Self;
            #[cfg(test)] pub fn with_history(hist: History) -> Self;   // for kittest, no thread
            pub fn draw(&mut self, ui: &mut egui::Ui); }    // the whole interface. App::ui only calls draw. Test: Harness::builder()…build_ui(|ui| mach.draw(ui))
impl eframe::App for Mach { fn ui(&mut self, ui: &mut egui::Ui, f: &mut eframe::Frame); }
```

`main.rs` accepts `--headless <seconds>` (runs the `Collector` without opening a window, prints one summary line per tick and its own CPU use at the end) and `--root <directory>`.

### 3.3 History budget

`History::push` stores `top_k(&s)`. The processes kept are the union of the top 16 by `cpu`, 16 by `mem`, 8 by `io_r + io_w` and 8 by `net_rx + net_tx` (48 at most). The apps kept are the union of 12 by `cpu`, 12 by `mem`, 4 by I/O and 4 by network (32 at most). `App` is computed from all processes before trimming, so an app's totals do not change. What is trimmed is added into `rest`. `procs` and `apps` change only every 2 seconds: on a tick without a process scan the `Collector` emits the very same old `Arc` again. `push` compares it with the previous live snapshot using `Arc::ptr_eq`, and on a match reuses the previous trimmed copy instead of calling `top_k`. `bytes()` counts each allocation once.

| Part | Size | Count | Total |
|---|---|---|---|
| `Sys` (32 cores × 12 B, 3 disks, 4 networks, 2 GPUs, scalars) | ~2.0 KB | 3,600 | 7.2 MB |
| `Proc` ~136 B × 48 | 6.5 KB | 1,800 | 11.7 MB |
| `App` ~144 B × 32 | 4.6 KB | 1,800 | 8.3 MB |
| `Verdict` (a `Msg` and a list of `Msg`) | ~0.2 KB | 3,600 | 0.7 MB |
| RAM leak `f32` series | 4 B | 360 × ~250 apps | 0.4 MB |
| Sum | | | ~28.3 MB, cap 32 MiB |

The test `history::budget` pushes 3,600 fake snapshots (1,300 processes, 250 apps, 32 cores), sharing the `Arc` in pairs as the real collector does, then asserts `bytes() <= 32 << 20`. An app that is missing from 6 RAM leak samples in a row has its series deleted, because container and `cmd:` keys change all the time. The RAM leak series stores `mem + swap` of every app, not just the top-K, because a slowly leaking app usually never makes the CPU top.

The process and app tables only have the top-K while rewound. The last row of the table says: "Only the heaviest processes were kept for that moment (48). Others: 1,224, 3.1% CPU and 2.4 GiB in total."

## 4. Data sources

Three ticks: the fast one on every snapshot (1 s), the medium one every 2 snapshots, the slow one every 5. Numbers from a sparser tick are kept unchanged in the snapshots in between. Each group of numbers divides its delta by the time since its own previous read (2 s, 5 s), not by `Snapshot.dt`, otherwise per-process CPU would come out double. Every sysfs read goes through `read_num` or the equivalent: a failing file only turns that one field into `None` and does not drop the whole group. Costs measured on the target machine for 1,253 processes: `stat` 8 ms, `statm` 5 ms, `io` 4 ms (372 files readable), `cgroup` 3.6 ms, `cmdline` 3.7 ms, `smaps_rollup` 431 ms. Scanning the fd links of 12,900 fds takes 33 ms.

| Number | Source | Formula | Tick |
|---|---|---|---|
| Total CPU, each core | `/proc/stat`, lines `cpu`, `cpuN` | busy = 1 − Δ(idle + iowait) / Δ(first 8 fields). `procs_running`, `procs_blocked` | 1 s |
| RAM, swap | `/proc/meminfo` | kB × 1024. avail = MemAvailable, cached = Cached + SReclaimable, anon = AnonPages | 1 s |
| Swap in and out, OOM | `/proc/vmstat` | Δpswpin, Δpswpout × page / dt, minus zram's I/O, gives `swap_disk`. Δoom_kill is added into a 60-second window; if `oom` in a top-level memory.events rises, it is a cgroup hitting its own limit (`oom_limit_60s`) | 1 s |
| PSI | `/proc/pressure/{cpu,memory,io,irq}` | `avg10`, and Δ`total` (µs) / (dt × 10⁶) × 100 | 1 s |
| Load, uptime | `/proc/loadavg`, `/proc/uptime` | | 1 s |
| Disk I/O | `/proc/diskstats` | Only devices present in `/sys/block`, skipping `loop*`, `ram*`, `zram*`, `dm-*`. Δsector × 512 / dt (fields 6 and 10). busy = Δio_ticks (field 13, ms) / (dt × 10) | 1 s |
| Network | `/proc/net/dev` | Δrx_bytes, Δtx_bytes / dt. Phys: has `/sys/class/net/X/device`. Tunnel: `DEVTYPE=wireguard` or has `tun_flags`. The rest (except `lo`) are merged into one Virt row. The total adds only Phys | 1 s |
| Package thermal throttling | `cpu0/thermal_throttle/package_throttle_total_time_ms` | Δ / dt, 5-second moving average | 1 s |
| Intel GPU | `/sys/class/drm/cardN/gt/gt0/{rc6_residency_ms,rps_act_freq_mhz}` | util ≈ 100 × (1 − Δrc6_ms / (dt × 1000)). Any card with the `i915` or `xe` driver | 1 s |
| RAPL | `/sys/class/powercap/intel-rapl:0/energy_uj` | W = ΔµJ / dt / 10⁶, handles wraparound using `max_energy_range_uj`. One trial read at startup, and if it fails, leave it | 1 s |
| Processes | `/proc/<pid>/{stat,statm}` | cpu = Δ(utime + stime) / CLK_TCK / dt × 100. mem = (resident − shared) × page. A process seen before and missing from this scan is dead | 2 s |
| Process I/O | `/proc/<pid>/io` | Δread_bytes, Δwrite_bytes / dt. The first EACCES is remembered by `ProcKey` and not retried | 2 s |
| Read only on a new `ProcKey` | `/proc/<pid>/{cgroup,cmdline}`, the uid of the `/proc/<pid>` directory | The `0::` line of cgroup. User names are looked up in `/etc/passwd` once | 2 s |
| CPU, I/O per unit | `<cg>/cpu.stat`, `<cg>/io.stat` if present | Δusage_usec / (dt × 10⁴) = % of one core. Δthrottled_usec / (dt × 10⁴) = % held back. Σ rbytes, wbytes | 2 s |
| TCP | `net::tcp_socks()` | Δ per socket, summed by cgroup id. The cgroup id is the inode of the LEAF cgroup directory (the full path in the `0::` line, for example `…konsole-80282.scope/tab(80305).scope`), so build the inode → app map from every `0::` path seen, not from `Unit.cg`. The first scan only takes the baseline. A newly seen socket has its counters counted too | 2 s |
| Frequency | `cpuN/cpufreq/scaling_cur_freq` | kHz / 1000 | 2 s |
| Temperatures, fans | `/sys/class/hwmon/*` | m°C / 1000, rpm. Rules below | 2 s |
| NVIDIA | NVML | util, memory, °C, mW / 1000, per-process samples | 2 s |
| fds of same-uid processes | `/proc/<pid>/fd/*` (readlink) | `socket:[ino]` builds the inode → `ProcKey` map. For `/dev/dri/*`, read `fdinfo/<fd>`: Σ `drm-engine-*` (ns), deduplicated by `drm-client-id`, Δ / dt for Intel GPU per process | 5 s |
| PSI per unit | `<cg>/{cpu,memory,io}.pressure` | `some avg10`. Only the kinds whose system-wide `some10` is ≥ 1 are read, otherwise 0 is recorded | 5 s |
| Swap, quota, freeze per unit | `memory.swap.current`, `cpu.max`, `cgroup.events` | `cpu.max` = "quota period", quota% = quota / period × 100, `max` means no limit. `frozen 1` | 5 s |
| Thermal throttling per core | `cpuN/thermal_throttle/core_throttle_count` | Δ > 0 sets `Core.throttled` | 5 s |
| Capacity | `/proc/self/mountinfo` + `libc::statvfs` | Only btrfs, ext4, xfs, f2fs, vfat, ntfs3, exfat. Deduplicated by source device, keeping the shortest mount point. `dm-N` is shown with the disk names from `/sys/block/dm-N/slaves` | 5 s |
| Battery | `/sys/class/power_supply/BAT*/` | pct = capacity. watts = voltage_now × current_now / 10¹², only when status is `Discharging`. health = charge_full / charge_full_design. eta = charge_now / current_now | 5 s |
| zram | `/sys/block/zram*/mm_stat` | Fields 1, 2, 3: orig, compr, used | 5 s |
| Read once | `cpuN/topology/core_id`, `/sys/devices/cpu_core/cpus`, `cpu_atom/cpus`, `/proc/cpuinfo` (model name), `/proc/self/cgroup` | | startup |
| Details of the viewed process | `status` (VmSwap), `smaps_rollup` (Pss), `exe`, `cwd`, `fd` count | | 2 s |

hwmon:
- `coretemp`: the label `Core N` is the core ID, not the logical CPU number. Assign the temperature to every `cpuM` whose `topology/core_id` is N (both HT threads get the same value). `Package id 0` goes into `Cpu.pkg_temp`.
- `nvme`: linked to `Disk.temp` through the `hwmonX/device` link, taking `temp1`.
- `BAT*`, `AC`, `ucsi_*`: skipped.
- Chips without labels: named after the chip (`spd5118` is "RAM", `iwlwifi*` is "Wi-Fi").
- Deduplicate by chip, not by value (two chips read a few ms apart, so the numbers can differ): when `dell_ddv` exists, drop all of `dell_smm`. On the target machine `dell_smm` has fan labels too, so the test needs a case where both chips have labels and the result is only 2 fans.

NVML: `dlopen("libnvidia-ml.so.1")` through `libc`, no extra crate. Functions needed: `nvmlInit_v2`, `nvmlShutdown`, `nvmlDeviceGetCount_v2`, `nvmlDeviceGetHandleByIndex_v2`, `nvmlDeviceGetName`, `nvmlDeviceGetUtilizationRates`, `nvmlDeviceGetMemoryInfo`, `nvmlDeviceGetTemperature(dev, 0, *mut u32)`, `nvmlDeviceGetPowerUsage` (mW), `nvmlDeviceGetProcessUtilization(dev, *mut Sample, *mut u32, last_ts: u64)`, `nvmlDeviceGetGraphicsRunningProcesses_v3`, `nvmlDeviceGetComputeRunningProcesses_v3`. All 12 symbols are in the 620 driver of the target machine. `#[repr(C)]` layouts: `Sample { pid: u32, time_stamp: u64, sm_util: u32, mem_util: u32, enc_util: u32, dec_util: u32 }`, `ProcessInfo { pid: u32, used_gpu_memory: u64, gpu_instance_id: u32, compute_instance_id: u32 }`, `Utilization { gpu: u32, memory: u32 }`, `Memory { total: u64, free: u64, used: u64 }`. Return code 0 is success, 7 is buffer too small (call again with the element count NVML reports). If a symbol is missing, drop only that number.

sock_diag: an `AF_NETLINK`, `SOCK_DGRAM`, `NETLINK_SOCK_DIAG` (4) socket. Send an `nlmsghdr` of type `SOCK_DIAG_BY_FAMILY` (20) with flags `NLM_F_REQUEST | NLM_F_DUMP`, followed by `inet_diag_req_v2 { family: AF_INET then AF_INET6, protocol: IPPROTO_TCP, ext: 1 << 1, pad: 0, states: 0xFFF & !(1 << 10), id: 48 bytes of 0 }`. Each returned message is a 72-byte `inet_diag_msg` (`uid` at offset 64, `inode` at offset 68) followed by attributes: `INET_DIAG_INFO` (2) is a `tcp_info` with `bytes_acked` at offset 120 and `bytes_received` at offset 128, both `u64`. `INET_DIAG_CGROUP_ID` (21) is a `u64`. `libc` lacks these constants, so they are declared in `net.rs`. Checked on the machine: `ss -tinO --cgroup` runs without root and shows the socket cgroup for every user. Limits that the interface must state: the column is named "Net/s" and its tooltip says it counts TCP only, UDP and QUIC are not seen, sockets in other network namespaces (containers) are not seen, and a socket closed between two scans loses its last bytes. `Coverage.net_bytes` tells the fraction seen.

Power per app:
- `share = app's cpu / Σ cpu of all apps`.
- With RAPL: `P` is the CPU package power. Without RAPL and with the battery discharging: `P` is the battery power (whole machine).
- `floor` = the lowest `P` in the last 600 seconds, needing at least 60 samples. `P_dynamic = max(0, P − floor)`. Until there are enough samples, `P_dynamic = P × cpu.total / 100`.
- `watts = P_dynamic × share`, plus `Gpu.watts × (app's gpu / Σ gpu)` for NVIDIA GPUs.
- With no source at all (the current state of the target machine: RAPL is readable only by root, the battery is `Not charging`): `watts = None`, the Power column shows `power_share` as a percentage, and the column header has the note "Watts cannot be measured: RAPL needs root and the battery is not discharging. This is a share by CPU time." With NVML, the GPU part is still shown in watts.
- `ponytail:` P-core and E-core CPU seconds are not told apart yet. Upgrade with weights by `CoreKind` once there is RAPL to check against.

## 5. Grouping apps and naming them

The input is the `0::<path>` line in `/proc/<pid>/cgroup`. The algorithm of `classify`:

1. The path is `/`: if `pid == 2` or `ppid == 2`, the key is `kernel`, the name "Linux kernel", the kind Kernel. Otherwise: key `other`, name "Outside any cgroup", kind Other.
2. Split on `/`. Skip every component ending in `.slice` and components of the form `user@<uid>.service`. The first component left is the **unit**, and everything deeper (`tab(9238).scope`, `container`, `main.scope`) belongs to it. `Unit.cg` is the path up to and including the unit. If no component is left (the process sits directly in a slice): the unit is the last slice.
3. Decode `\xNN` in the unit name with `unescape`, then compare against the table below and take the first matching row.

| Unit name pattern (after decoding) | key | Display name | Kind |
|---|---|---|---|
| `app-<id>-<number>.scope`, `app-<id>@<something>.service`, `app-<id>.service` | `app:<id>` | `Name[<language>]` or `Name` of `<id>.desktop`, else `<id>` | Desktop |
| parent slice is `app-dbus-:<a>.<b>-<id>.slice` | `app:<id>` | as above | Desktop |
| `tmux-spawn-*.scope`, `run-*.scope`, `vte-spawn-*.scope` | `cmd:<main command>` | `<main command>` | Command |
| `libpod-<id64>.scope`, `libpod-conmon-<id64>.scope`, `docker-<id64>.scope`, `crio-<id64>.scope` | `ctr:<first 12 characters>` | `<main command> (podman <12 characters>)` | Container |
| `session-<n>.scope` | `session:<n>` | "Login session <n>" | Session |
| `init.scope` under `user@<uid>.service` | `user-systemd` | "systemd (user session)" | Session |
| `init.scope` at the root | `sys:init` | "systemd (PID 1)" | System |
| `<name>@<instance>.service` | `svc:<name>@`, system ones `sys:<name>@` | `<name>` | Service or System |
| `<name>.service`, `<name>.scope`, `<name>.socket`, `<name>.mount` | `svc:<name>`, system ones `sys:<name>` | `<name>` | Service or System |
| anything else | `unit:<name>` | `<name>` | Other |

The kind is Service when the path goes through `user@<uid>.service` and System when it does not. Several cgroups with the same key merge into one `App` with several `Unit`s. The display name gets "×n" added when there are two units or more; the interface appends it, it is not stored in `name`.

Main command (the rows with `by_command`): among the unit's processes, take the one with the smallest `start` whose `comm` is not in the shell set `{sh, bash, zsh, fish, dash, tmux, tmux: server, login, su, sudo}`. If all are shells, take the `comm` of the process with the smallest `start`. `collect.rs` does this step once it has the unit's process list, then writes it into `key` and `name`.

A terminal tab (`tab(9238).scope`) is merged into the terminal app, marked with a `ponytail:` comment in the code; split it by main command like tmux when someone needs it. `Namer::desktop(id)` looks for `<id>.desktop` in `~/.local/share/applications`, `/usr/share/applications`, `/var/lib/flatpak/exports/share/applications`, reads `Name[<language>]` and then `Name` in the `[Desktop Entry]` group, and caches not-found results too.

| cgroup path | key | Name |
|---|---|---|
| `/user.slice/user-1000.slice/user@1000.service/app.slice/app-com.google.Chrome-9076.scope` | `app:com.google.Chrome` | Google Chrome |
| `…/app.slice/app-org.kde.kate@83fb….service` | `app:org.kde.kate` | Kate |
| `…/app.slice/app-firefox\x2ddeveloper\x2dedition@1c0e….service` | `app:firefox-developer-edition` | Firefox Developer Edition |
| `…/app.slice/app-dbus\x2d:1.2\x2dorg.telegram.desktop.slice/dbus-:1.2-org.telegram.desktop@0.service` | `app:org.telegram.desktop` | Telegram |
| `…/app.slice/app-org.kde.konsole-9080.scope/tab(9238).scope` | `app:org.kde.konsole` | Konsole |
| `…/app.slice/tmux-spawn-512ab826-….scope` (zsh, then cargo, rustc) | `cmd:cargo` | cargo |
| `…/app.slice/tmux-spawn-77aa….scope` (only zsh) | `cmd:zsh` | zsh |
| `…/app.slice/drkonqi-coredump-launcher@39-557257-0.service` (15 of them) | `svc:drkonqi-coredump-launcher@` | drkonqi-coredump-launcher ×15 |
| `…/session.slice/plasma-kwin_wayland.service` | `svc:plasma-kwin_wayland` | plasma-kwin_wayland |
| `/machine.slice/libpod-3f2a9c….scope/container` (postgres) | `ctr:3f2a9c1b77d0` | postgres (podman 3f2a9c1b77d0) |
| `/machine.slice/libpod-conmon-3f2a9c….scope` | `ctr:3f2a9c1b77d0` | same app as the row above |
| `/system.slice/system-getty.slice/getty@tty1.service` | `sys:getty@` | getty |

Protection rules `guard(key, unit, own_cg, uid)`, checked in order:

1. `own_cg` equals `unit.cg` or lies under it: `Own`. When `mach` is opened from tmux or Konsole, that very scope is protected, otherwise freezing it would freeze `mach` too.
2. `unit.cg` does not start with `/user.slice/user-<uid>.slice/user@<uid>.service/`: `NoPerm`.
3. The rest starts with neither `app.slice/` nor `user.slice/libpod-`: `Session`. This rule covers `session.slice` (kwin, plasmashell, dbus-broker, pipewire), `background.slice`, `init.scope`.
4. `key` starts with one of `svc:dbus`, `svc:dconf`, `svc:xdg-desktop-portal`, `svc:plasma-`, `svc:pipewire`, `svc:wireplumber`, `app:org.freedesktop.`, `app:org.a11y.`, `app:org.kde.kwalletd`, `app:org.fcitx.` (input method): `Session`. Apps opened over DBus such as Telegram (`app:org.telegram.desktop`) are not caught by this rule.
5. Otherwise: `Free`.

`App.guard` is the most severe level among its units, in the order `Own > Session > NoPerm > Free`. The interface still draws the buttons but disables them, with the reason: "mach is running here", "Part of your desktop session, touching it may kill your screen", "Needs root".

Actions on an app run for each unit, and `Unit.name` is passed verbatim as a single argv argument (no shell, no `\x2d` decoding): `systemctl --user set-property --runtime <unit> CPUQuota=<n>%` (remove the limit: `CPUQuota=`), `systemctl --user freeze <unit>`, `thaw <unit>`, `stop <unit>`. Each command has 5 seconds; past that the child process is killed and an error is reported. The preset limits are 25, 50, 100, 200. While rewound, the action buttons still act on the present: the target is looked up by `App.key` or `ProcKey` in `hist.live()`, and if it is gone the button is disabled with "No longer running."

When sched_ext is active, the limit is by number of cores (1, 2, 4) instead of percentage, because that scheduler may ignore `cpu.max` (`scx_bpfland` 1.1.5: set to 50%, it still ran at 92 to 100% of one core). `cpuset` is not delegated to the user session, so `sched_setaffinity` is applied to every thread in the unit cgroup and its child cgroups, going over them again until no thread changes. The kernel holds every scheduler to the affinity. `act::pick` takes one CPU per physical core, preferring E-cores, rotated by app key so two apps do not share a core. The core count is not remembered inside the app but read back from the machine on every scan (`App.cores`), so reopening `mach` still shows the limit and can still remove it. "No limit" removes both kinds, and only touches processes that are limited.

Signals and renice for a process: `pidfd_open(pid)` (`libc::SYS_pidfd_open`), reread `/proc/<pid>/stat`, compare `start` with `ProcKey.start`; if they differ, report "The process has already ended." and stop. If they match, `pidfd_send_signal`. Renice: after the comparison, `poll` the pidfd to make sure the process has not exited, and only then `setpriority(PRIO_PROCESS, pid, nice)`. The pid of `mach` itself, pid 1 and kernel threads are refused. A process of an app with guard `Session` or of kind Session (`session-N.scope`, where startplasma or a compositor started from a tty lives) can still be signalled, but the confirmation dialog is painted in danger and states the consequence. KILL and "End app" always go through a confirmation dialog that names the target: a button "End Chrome (54 processes)" and a button "Cancel".

## 6. Diagnosis

The PSI of a cgroup says who is having to wait, not who caused it. So the diagnosis has three separate parts: the symptom (system-wide PSI), who uses the most (usage delta), who waits the longest (PSI per unit). Words used: "using the most", "holding the most", "reading and writing the most", "waiting the longest". Banned words: "caused by", "slowed down by", "culprit".

Rules are checked from top to bottom and the first one whose condition holds wins. `X.some10` is `sys.psi.X.some10`.

| # | Cause | Condition | Level | Main sentence (`line`) |
|---|---|---|---|---|
| 0 | Warmup | `seq < 3` | Note | Sampling. |
| 1 | Oom | `mem.oom_60s > 0` | Crit | Out of memory: the kernel killed {n} processes in the last minute. |
| 2 | Memory | `mem.full10 ≥ 5` or `mem.some10 ≥ 20`: Crit. `mem.some10 ≥ 5`: Warn | | Low on memory: programs spend {some10} of their time waiting for it. |
| 3 | Thermal | `throttle_ms ≥ 400` and `total ≥ 50`: Crit. The remaining `≥ 100` cases are checked after rule 5: `total ≥ 50` is Warn, below that Note | | CPU is throttling from heat: {pkg_temp}°C, held back {throttle_ms} ms every second. |
| 4 | Io | `io.full10 ≥ 10` or `io.some10 ≥ 25`: Crit. `io.some10 ≥ 10`: Warn | | Disk is the bottleneck: programs spend {some10} of their time waiting for I/O. |
| 5 | Cpu | `cpu.some10 ≥ 50` and `total ≥ 85`: Crit. `cpu.some10 ≥ 20` and `total ≥ 85`: Warn | | CPU is overloaded: programs spend {some10} of their time waiting for a turn. |
| 1b | Oom | `mem.oom_limit_60s > 0` | Note | The kernel killed {n} processes that hit their own memory limit in the last minute. Checked right before rule 6. |
| 6 | Quota | some app has `throttled ≥ 10` | Note | {A} is hitting its {quota} CPU limit: held back {throttled} of the time. |
| 7 | Cpu | `cpu.some10 ≥ 20` and `total < 60` (from 60 to 85 it says "CPU is busy: programs spend {some10} of their time waiting for a turn.") | Note | Something is waiting for CPU even though {100 − total} of it is idle. |
| 8 | Swap | `swap_out ≥ 10 MiB/s` | Note | Swapping out {swap_out}, though nothing is waiting yet. |
| 9 | Gpu | some GPU has `util ≥ 95` | Note | {GPU name} is at {util}, {temp}°C. |
| 10 | Irq | `irq_full10 ≥ 5` | Note | The kernel spends {irq_full10} of its time handling interrupts. |
| 11 | Leak | `leak.is_some()` | Note | {A} may be leaking memory: growing {rate}/min steadily for {window}. |
| 12 | Fine | everything else | Ok | Running fine. |

Secondary sentences (`detail`), assembled from the parts that have data:

- The "most" part: at most the two apps that lead the rule's measure (Memory and Oom: `mem + swap`. Cpu and Thermal: `cpu`. Io: `io_r + io_w`. Gpu: `gpu`), naming only apps with at least 15% of the total. Pattern: "Holding the most: Chrome 18.4 GiB, Firefox 6.1 GiB." or "Using the most: cargo 14.2 cores." (`cpu / 100` cores).
- The "longest wait" part: the app with the largest `psi[kind]`, from 5 up, Kernel excluded. Pattern: "Waiting the longest: Kate (31%)." While PSI per unit has not been read, this part is left out, no guessing.
- Memory adds: "{avail} of RAM free, {swap_used} of swap used." If `leak` is the leading app, add "{A} is growing {rate}/min."
- Io: if `swap_disk ≥ 20 MiB/s` and it is more than half of the disk reads and writes, the first part is "Most of it is swap ({speed}); the root cause is still a lack of RAM." If `cov.io_bytes < 0.5`, the "most" part is replaced by "Can't point to a program yet: only {io_bytes} of reads and writes can be traced to apps ({r}/{n} processes let their numbers be read)." Always add "Disk {name} is {busy} busy."
- Rule 7: "The numbers at hand don't show why."
- Irq: "It can't be attributed to any program."
- Leak: if `eta_s` has a value, "At this rate RAM and swap run out in about {dur} (at {clock})."
- Fine: "CPU {total}, {avail} of RAM free, nothing is waiting."

When `psi.ok == false`, rules 2, 4, 5, 7 switch their conditions to usage: Memory when `avail < 5%` of `total` ("Almost out of memory: {avail} still free."), Cpu when `total ≥ 95` ("The CPU is running flat out."), and Io and rule 7 are dropped. Both sentences are at level Warn. Every secondary part gets added: "This machine doesn't allow reading PSI, so there's no telling which programs are waiting."

`focus` is the key of the first app in the "most" part; for Quota and Leak it is app {A} itself. Clicking the verdict strip opens the Apps tab and selects that app.

RAM leaks (`History::leak`), recomputed every 10 snapshots:

- For each app with 30 samples or more (5 minutes): `linreg` over at most the 180 most recent samples. An app is suspected when the slope is positive, `r² ≥ 0.9`, the growth within the window is ≥ max(64 MiB, 10% of the first value) and at least 80% of consecutive steps do not go down. The app with the largest slope is chosen.
- The measure is `mem + swap` (RssAnon and swap), not `memory.current`: a growing page cache is not a leak.
- `eta_s`: `linreg` over `mem.avail + (swap_total − swap_used)` of the last 600 snapshots. If the slope is negative and `r² ≥ 0.8`, `eta_s = current value / −slope`; past 24 hours it is `None`.

## 7. Visual design

### 7.1 Idea: an indigo-dyed core sample

The left half of the window is a core sample: each second settles into a layer, the present on top, older the deeper it goes. The right half is the tables at the selected moment. CPU cores are printed in indigo ink on shell paper, and every other resource has its own colour and keeps it everywhere: the history column, table cells, the details pane, the section headings of the Machine tab. Danger and caution are only for alarms. The colours come from the materials of Vietnamese folk prints: shell powder (canvas), charcoal (primary), vermilion (danger), pagoda tree flower (caution), indigo (accent).

There was one version with the history laid out horizontally on top. Putting the two side by side, the vertical layout is better: the table shows more rows (at 1440×900, 31 instead of 17 with the details pane closed, 22 instead of 17 with it open), each core is easier to see, and the window has a shape of its own. The current vertical version keeps the resource colours, the big numbers in the column header, the menu, the details pane and the key set of the horizontal one.

Deliberately avoided: orange-purple gradients, rounded cards with shadows, terminal-style widgets, letter-spaced all-caps labels, "A · B · C" strings. A 4 px corner radius is used only for clickable things and number cells in tables. No shadows, no decorative gradients. What is allowed to stand out is the history column.

### 7.2 Colours

| Name | Hex | Used for | Contrast on canvas |
|---|---|---|---|
| canvas | `#ECEDE7` | Background | |
| panel | `#DFE1D9` | Secondary background: hovered row, track background, area with no data yet | 1.12 |
| rule | `#B4B8AD` | Lines, dividers, the midpoint of a comparison. Not for text | 1.71 |
| muted | `#555A52` | Secondary text, axis labels | 6.00 (on panel 5.36) |
| primary | `#1C1B1A` | Main text, surface border | 14.61 |
| accent | `#1F3F6E` | What is selected: tab, row bar, focus border; "up" on the Compare tab | 8.94 |
| danger | `#B32A18` | Critical, the cross-section cursor | 5.47 (on panel 4.88) |
| caution | `#E2B32A` | Warnings. Only for filled areas, never for text. Primary text on caution reaches 8.78 | 1.66 |

Every text and background pair in use passes WCAG AA 4.5:1: primary, muted, accent, danger on canvas and on panel, canvas on accent (8.94), canvas on danger (5.47), primary on caution.

The "indigo strata" heatmap ramp, nine stops at 0, 12.5, 25, … 100% load:

`#DFE8ED #B6D2E5 #8BBBDD #65A0D3 #4682C3 #2E63AB #204689 #172D60 #0E1A37`

`theme::ramp` builds a 256-entry LUT by linear sRGB interpolation between neighbouring stops. OKLab lightness falls evenly from 0.926 to 0.225, smallest step 0.076. Machado colour blindness simulation at severity 1.0: protan smallest step 0.067, deutan 0.079, still monotonic. Hue range 33°, one colour family. The palette checker `validate_palette.js --ordinal` passes three items (monotonic, step spacing, single hue) and fails "light end ≥ 2:1 against the background". That failure is on purpose: 0% load must look like blank paper. As a result a cell reaches 2:1 against the background only from 37.5% load and 3:1 from 50%. To make up for it: hovering always shows the number, and the present strip draws each core's load as bar length.

The dark set (`theme::DARK`) keeps the names and meanings and changes the values: charcoal-dyed paper printed in shell white.

| Name | Hex | Contrast on canvas | on panel |
|---|---|---|---|
| canvas | `#16191C` | | |
| panel | `#22272B` | 1.17 | |
| rule | `#434A4F` | 1.96 | 1.67 |
| muted | `#A2A89F` | 7.26 | 6.20 |
| primary | `#E9EAE3` | 14.57 | 12.45 |
| accent | `#86B8E6` | 8.41 | 7.19 |
| danger | `#F0674E` | 5.68 | 4.85 |
| caution | `#E2B32A` | 9.00 | 7.69 |

Dark ramp: `#1F2B39 #0D3D68 #045188 #0265A5 #147BBE #3191D3 #52A7E3 #76BDEE #9ED2F5`. Light and dark are reversed so the meaning stays: an idle core sinks into the background, a busy core stands out most. The busy end stops at light blue (OKLab 0.84) instead of going to white, because on a machine running flat out half the window is that colour. Smallest step ΔE 6.9 for normal vision, 6.7 protan, 6.8 deutan. `validate_palette.js --ordinal --mode dark` passes three items and fails exactly "pale end ≥ 2:1", like the light set, for the same reason. Danger is ΔE 18 or more from every ramp stop. Primary text on caution is only 1.62, so nothing is ever written on caution.

The choice is saved in `mach/theme` (`dark` or `light`), next to `lang` and `motion`. With no file yet, the app asks xdg-desktop-portal for `color-scheme` through `busctl` at startup (a few ms on the target machine). With no answer after 1 second, or no portal, the light set is used. The waiting happens on a separate thread, because `busctl`'s `--timeout` does not bound the connection step. Winit cannot report this on Linux. Changing colours while running discards the half-drawn frame (`request_discard`) and redraws at once, so no frame mixes the two sets. Holding the `D` key switches only once. The title bar drawn by KWin follows the desktop's colours, not the app's.

Resource colours (`theme::hue`), for lines, margin bars and section headings:

| Resource | Light | Dark |
|---|---|---|
| CPU | `#065DA0` | `#57A0E8` |
| Memory, swap | `#45802E` | `#70AC5B` |
| GPU | `#AB437B` | `#E072AA` |
| Disk | `#573FA3` | `#8772DC` |
| Network | `#158E77` | `#3CB2A5` |

Two more colours are mixed rather than declared: `picked()` is the background of the selected row (accent mixed 15% into canvas, 20% in the dark set), and `tint(paper, resource, v)` is the background of a number cell, strength following the square root of `v`, 42% at most. A test keeps primary text on the strongest cell, on all three backgrounds (canvas, panel, selected row), at 4.5:1 or more.

Colour by job:

- Magnitude of CPU over time: the indigo ramp. Magnitude in a table cell: `tint` in the column's colour. No hot ramp, so that danger and caution always mean an alarm.
- Resource identity: `hue`, always with the name. Text never takes a resource colour.
- Polarity (Compare tab): accent is up, muted is down, rule is the midpoint, always with a `+` or `−` sign and the two directions of the bar. No danger, because an increase is not an alarm.
- State: never by colour alone. Note: a hollow circle in primary. Warn: a caution triangle outlined in primary. Crit: a danger diamond. All drawn with the painter and accompanied by text.
- Strokes drawn over the heatmap (cursor, marks A and B) are always two-tone: a danger or primary core with a 1 px canvas border on each side. On pale areas the danger stands out, on dark areas the canvas border does (ΔE of danger against every ramp stop ≥ 19 in all three vision modes).
- The three kinds of pressure (CPU, RAM, disk) in the Wait track are told apart by position, shaded in progressively darker grey.
- Apps get no colours of their own. An app is identified by text.

### 7.3 Type

| Role | Font | Source file on the machine | Style |
|---|---|---|---|
| Text and headings | Bricolage Grotesque | `~/.local/share/fonts/fonts-main/ofl/bricolagegrotesque/BricolageGrotesque[opsz,wdth,wght].ttf` | Variable, OFL 1.1, 408 KB |
| Numbers | IBM Plex Mono | `~/.local/share/fonts/fonts-main/ofl/ibmplexmono/IBMPlexMono-Regular.ttf` and `IBMPlexMono-SemiBold.ttf` | Static, OFL 1.1, 136 KB and 140 KB |

All three files have all 134 precomposed Vietnamese letters plus `đ`, `Đ`, `₫` (checked with `fc-query`), and have `← ↑ → ↓ × ° µ ≥ ≤ ≈ ± −`. None has `▲ ▼ ◆ ● ○ ■ □`. Those characters are banned from interface strings; every geometric symbol is drawn with the painter. Copy them into `assets/` as `BricolageGrotesque.ttf`, `IBMPlexMono-Regular.ttf`, `IBMPlexMono-SemiBold.ttf`, with the two `OFL.txt` files renamed to `OFL-Bricolage.txt` and `OFL-Plex.txt`. Load them with `include_bytes!`. IBM Plex Mono is the terminal font the user uses every day. Do not replace it with JetBrains Mono, the user has turned that down.

`theme::install` starts from `FontDefinitions::empty()` and adds only the three fonts above, so that kittest (which panics on a missing glyph) catches every character outside the set. The real app turns on `NativeOptions::system_font_fallback` so that process names with CJK characters still show.

Bricolage is a variable font whose defaults are `opsz 96, wght 800`, which is very heavy. Coordinates must be set for each role. `FontData::tweak.coords` sets the default for `Face::Text`. The other roles set them through `RichText::variations` or `TextFormat::coords` (seen in `egui-0.38.1/src/widget_text.rs` and `epaint-0.38.1/src/text/text_layout_types.rs`).

| `Face` | Font | Coordinates |
|---|---|---|
| `Text` | Bricolage | opsz 14, wdth 100, wght 450 |
| `Strong` | Bricolage | opsz 14, wdth 100, wght 650 |
| `Display` | Bricolage | opsz 48, wdth 75, wght 700 |
| `Num` | Plex Mono Regular | |
| `NumStrong` | Plex Mono SemiBold | |

Type scale (egui points): 11 for axis labels and notes, 13 for numbers in tables (units at 11), 14 for app and process names, 15 for body, 20 for the clock, 28 for the verdict sentence. Table rows are 24 high. All numbers in tables use `Num`, right-aligned. Names and prose use `Text`, left-aligned. Labels are in sentence case.

### 7.4 Layout

Drawn at 1440×900. The block characters are only for illustration; in the app they are textures and painter shapes:

```
┌──────────────────────────────────────────────────────────────────────────────────────────┐
│ mach ▲ Low on memory: programs spend 12% of their time waiting for it.  [?][◐][EN] 22:14:07 │ 64
├──────────────────────────────────────────┬───────────────────────────────────────────────┤
│ 5 min  CPU       0▁▃▆100% Mem GPU Disk …  │ Apps  Processes  Machine  Compare  [⌕ Filter ×] │ 44
│ [−][+] 59% 69°C           95% 21% 62M     ├───────────────────────────────────────────────┤
│        P 0–15 95%  E 24%          ≤100M   │ Name       Procs CPU, 2 min  CPU  RAM  Swap …  │ 28
│  now   ▇▇▇▇▇▇▇▇▇▇  ▂▁▃▁▂▁  ▇  ▂  ▅▃       │ cargo          5 ███████▓█  279% 900M        │ 24
│        ░▒▓█▒░░▒▓█  ░░▒░░░  ▌  ▎   ╿       │ Chrome ×2     55 ░▒▓█▓▒░▒▓   19% 6.1G        │
│ 11:51 ▲▒▓█▒░░▒▓██  ░▒░░░▒  ▌  ▍   ╿       │ …                                             │
│ 11:50 ┃▓█▒░░▒▓██▒  ▒░░░▒░  ▌  ▌   ╿       ├───────────────────────────────────────────────┤
│       ◆█▒░░▒▓██▒░  ░░░▒░░  ▍  ▌   ╿       │ Chrome  [25%][50%] … [Freeze][End app]     ×  │ 220
│ 11:49  ▒░░▒▓██▒░░  ░░▒░░░  ▍  ▍   ╿       │ numbers, CPU and RAM, 10 minutes              │
└──────────────────────────────────────────┴───────────────────────────────────────────────┘
                    620                                         820
```

- The verdict strip is 64 high: app name, state shape, `line` (`Display` 28, two lines at most, dropping to size 20 when too long), `detail`, the `?` button (shortcuts), the light/dark button, the language button, the clock. At Crit the whole strip has a danger background with canvas text. At Warn there is a caution bar 8 thick on the left edge. While rewound, the clock shows the time being viewed and there is an inverted "Back to live" button.
- The history column runs the full height of the window, 620 to 760 wide (40% of the width) when the window is 1280 or more, 380 from 900. Narrower than 900 it becomes the first tab, "History", and takes the whole window. `Plan::new` divides the space: the cores get at most 448, rounded down to physical pixels, and the rest is split evenly among the five resource tracks.
  - The column header is 64 high: colour bar, name, big value, and at the bottom the scale (Disk, Net) or the separate loads of the P and E groups. Hovering gives the full sentence. Clicking goes to the Apps tab sorted by that resource.
  - The surface strip is 56 high: the load at the moment being viewed, growing up from the ground.
  - The body: one column per core, P and E separated by a gap, a caution bar on the left edge of a core marking when it was thermally throttled. Memory and GPU: a filled line. Disk and Net: read and receive go left, write and send go right, on a square root scale (the tooltip says so). Wait: three bands for CPU, RAM, disk.
  - The hour column: events from `History::events`, the state shape with a caution or danger bar exactly as long as that episode. Hovering shows that moment's diagnosis, clicking jumps there.
  - Zoom: the − and + buttons, or Ctrl and the mouse wheel. From 8 px per tick to 5 ticks per px. While the history is still short, a larger level is picked automatically. The wheel scrolls.
  - When the cursor is gone, whether by key, by button or by falling out of the ring buffer, the column returns to the present. If a window that gets shorter hides the cursor, the column scrolls to follow; if the user scrolled away from the cursor themselves, it is left alone.
  - The hour column of the narrow version is 44 wide, so the cursor's time tag shows only hours and minutes (the clock on the verdict strip has the seconds), and spans of an hour or more are written compactly as "1h41".
  - A `gap` tick is drawn hatched. Where there is no data yet it says "Recording since …".
- Keys: `← →` are always time (one minute with Shift), `↑ ↓ PgUp PgDn` are always the table, wherever the focus is. `Enter` opens an app, `Home` returns to live, `A` and `B` set the marks, `/` goes to the filter box, `1` to `4` switch tabs, `D` switches light and dark, `?` shows the shortcut sheet. `Esc` steps back one stage at a time: close the details pane, then clear the filter box, then go live. `Delete` ends the selected app or process and always asks first, even when the matching button does not.
- Tables: number cells are tinted by magnitude (CPU against one core, RAM and swap against a quarter of RAM, disk against 100 MiB/s, network against 10 MiB/s). A 0 is left blank, unreadable is a dash. Dimmed rows (frozen, exited) are not tinted. The name column stops at 340, and spare space goes to the drawn columns (the CPU band, the Compare bars).
- The details pane is 400 wide on the right when the table area is at least 1100 wide and 400 high; otherwise it sits below the table, 220 high, leaving the table at least three rows. The button row is always near the top of the pane, so a short window only cuts off numbers, not buttons. Close it with the × button or `Esc`.
- Right-click a row: an app has open processes, view in the Processes tab, freeze, end; a process has Terminate, Kill, Pause. Confirmation and locking follow exactly the rules of the buttons in the details pane, because both call the same function (`ask_app`, `ask_signal`). The menu names the target at the top, and the table does not re-sort while the menu is open. With the details pane closed, the result appears as a line at the bottom of the table.

Four tabs:

- Apps: Name (with ×n and the labels "frozen", "limited to 50%"), Kind, Procs, CPU over the last 2 minutes, CPU, RAM, Swap, Disk/s, Net/s, GPU, Power. As it narrows, Kind, Swap, GPU, Power, Disk are dropped first and only then the CPU band; at window width 1440 only Kind is dropped. The column used for sorting is never dropped. The details pane has all the numbers and two 10-minute lines for CPU and RAM.
- Processes: PID, Name and command line, User, CPU, RAM, Disk/s, Net/s, GPU, Threads, Nice, State. The Tree button builds a tree by `ppid`. A name or command line that is cut off shows in full on hover.
- Machine: a core grid of 16, 8, 4 or 2 columns, a caution bar marking a core that is being throttled. Below it, three columns from width 1200, two from 640: memory and pressure, disks and network, GPU with power and temperatures. A tall window adds per-device history.
- Compare: the two marks A and B, diverging bars for the whole machine and then for apps following `diff`. A `None` value says "outside top at A".

The filter box applies to both tables. Syntax: tokens are separated by spaces and all must match. `cpu`, `ram`, `io`, `net`, `gpu`, `pid`, `nice`, `threads` take `>`, `<`, `>=`, `<=`, `=`. Numbers for `ram`, `io`, `net` accept the suffixes `K`, `M`, `G` (base 1024), and without a suffix mean MiB. `user:`, `app:`, `state:` match case-insensitively. `app=<key>` matches exactly one app by `App.key`; a key with spaces is written `app="cmd:a b"`. A bare token searches `name`, `cmd` and the app name, ignoring case and Vietnamese diacritics. A `!` prefix negates. A bad token is painted in danger, and the other tokens still apply.

A screen may use a fractional scale such as 0.84 or 0.75, so core column widths and row heights are computed in physical pixels and then divided by `pixels_per_point`, to keep cell edges from blurring.

### 7.5 The heatmap is a texture

Measured: drawing 6,000 rectangles at 30 frames/second costs 8% of one core. So the core grid is one `TextureHandle` with the `TextureOptions::NEAREST` filter, drawn twice with `painter.image` (once per core group, selecting a UV region). The texture and the lines are rebuilt only on a new snapshot, a zoom change, scrolling, a colour change or a language change. Measured on the target machine: a frame without a rebuild 24 µs, a frame with a rebuild 0.4 ms at the default level, 1.5 ms at the farthest level.

The CPU band in the app table is also one texture for all visible rows: 120 columns, one row per app, rebuilt on a new tick or when the visible list changes. The stored copy keeps only the 12 apps using the most CPU plus a few that are heavy in other ways: a missing app is drawn as 0 when the 12th app uses less than 5% of one core, and otherwise left blank because it is unknown. The whole Apps tab with 220 apps draws in 0.17 ms per frame.

### 7.6 Motion

The settling beat is the app's signature: each second new data strikes a beat on the ground and then settles into a layer. It runs for 400 ms after every snapshot, only when the window has focus, using `request_repaint_after(33 ms)`, which is about 12 frames per second. Three phases overlap, `t` in ms from the snapshot's arrival:

| Phase | Time | What happens | Data driving it |
|---|---|---|---|
| Pulse | 0 to 160 | The bars in the surface strip change from the old value to the new, a wave sweeps from the first core to the last column, the caps bounce up and come back | old and new busy of each core |
| Grains fall | 100 to 340 | Each core drops `round(busy × 6 / 100)` grains of 2×2 px from the top of its bar to the ground, where they collect into a slab. Grains take the core's ramp colour | busy |
| Settle | 240 to 400 | The whole history slides down exactly one row and the slab sinks into it | the new row of `core_rows` |

At most 192 grains, drawn directly with `painter.rect_filled`. A grain's position is computed from `t`, the core number and the grain index, with no state and no random numbers, so a snapshot test can capture mid-beat.

- Once, when the app opens: the history is revealed from the ground down over 700 ms.
- Without focus: no motion, 1 frame per snapshot. Minimised or covered (`ViewportInfo::minimized`, `occluded`): nothing is drawn, the collector thread still records history.
- No hover effect on table rows, no fade when switching tabs.
- Data tables do not interpolate. A number that changes changes at once.
- The `M` key turns all motion off and on, for people who are bothered by animation. It starts off when there is no GPU: in a Windows virtual machine the animation took 291% of a core.

## 8. Testing and measuring

### 8.1 Before merging

1. `cargo fmt`, `cargo clippy --all-targets -- -D warnings` and `cargo test` are clean.
2. If the interface changed, run `UPDATE_SNAPSHOTS=1 cargo test snap_`, then open every changed PNG in `tests/snapshots/` and compare it with section 7. A green test is not enough, the pictures must be looked at. To see it with real data: `MACH_SHOT=70 cargo test --release real_pictures -- --ignored`, pictures come out as `target/real-*.png`.
3. Measure with `./target/release/mach --headless 60`. To measure the window, run it in a virtual KWin so it does not steal focus or touch the real session's shortcuts: `dbus-run-session -- kwin_wayland --virtual --no-global-shortcuts --exit-with-session <script>`, with a temporary `XDG_RUNTIME_DIR` and `XDG_CONFIG_HOME`. `MACH_STAT=1` prints frames per second, `MACH_EXIT=<seconds>` makes it quit by itself. Compare with the table in section 1.
4. Reread the diff: a PID vanishing halfway, an odd failing sysfs file, division by 0 when `dt` or a delta is 0, counters wrapping or going backwards, `unwrap` on data read from the machine.

Tests never send signals or call `systemctl` on anything other than child processes and temporary units that the test itself created. Tests that touch the real machine are all `#[ignore]`: `cargo test --release act_unit -- --ignored --test-threads 1`.

## 9. Risks

| Risk | Mitigation |
|---|---|
| egui 0.38's variable font coordinates do not produce different weights | Check with snapshots. If broken, cut Bricolage into three static files with `fonttools varLib.instancer`, keeping `Face` |
| wgpu draws extra frames despite `request_repaint_after` | Use `request_repaint_after(1 ms)` instead of `request_repaint()`, and there is the `MACH_STAT=1` frame counter |
| Snapshots differ between adapters | Pin the Intel adapter for kittest. Keep the default threshold of 0.6 |
| A wrong NVML struct layout corrupts memory | Only four structs, checked against `nvml.h` API 12. A test checks `size_of`: `Sample` 32, `ProcessInfo` 24, `Memory` 24, `Utilization` 8 bytes. A non-zero return code drops the sample |
| `INET_DIAG_CGROUP_ID` is missing on other kernels | Fall back to the inode map from the fd scan. `Coverage.net_bytes` reports the coverage |
| TCP does not see QUIC, and the user thinks an app uses no network | The "Net/s" column says in its tooltip that it counts TCP only, and gives the coverage |
| The user trusts the diagnosis more than the data allows | Wording as in section 6. When data is missing, say so. There is a verbatim test |
| Freezing the wrong thing kills the session | `guard` by cgroup position, a list of names, a check of `mach`'s own cgroup. `act::run` checks again and does not trust the interface |
| A PID is reused between the click and the signal | pidfd and comparing `start`. For renice a gap of a few microseconds remains between `poll` and `setpriority`, accepted because `pid_max` is 4,194,304 |
| The collector thread is overloaded with 10,000 processes | Drop missed deadlines, `gap` when `dt > 3`. Spread the fd scan over several ticks |

## 10. Multiple languages

- English by default, no locale detection. Vietnamese is included. To add a language: add `lang/<code>.po` and one line in `i18n::LANGS`, without changing any call site.
- The English sentence in the code is the key: `tr("…")`, `trf("… {n}", &[("n", &x)])`. A key held in a `const` is wrapped in `key("…")` and passed to `tr` at draw time. Text stored in the history (diagnosis sentences) is a `Msg` with `Arg`s, translated at draw time.
- Numbers follow the language: `1,272.4` and `1.272,4`, taken from `Lang.dec`, `Lang.group`.
- The app name also goes through `tr`: "mach" in English, "mạch" in Vietnamese, both in the window title and in the `.desktop` file.
- Choosing the language: a code button ("EN") next to the clock on the verdict strip, which opens a list of language names (`egui::Popup::menu`). Saved in `i18n::file()`; tests must not write the real file. The `--lang <code>` flag wins over the file.
- Fixed app names ("Linux kernel", "Outside any cgroup", "Login session {n}", "systemd (user session)") are translated at draw time. `Namer` reads `Name[<code>]`, and a language change clears the name cache.
- Tests: `every_language_is_complete` scans the keys in the code and checks them against every `.po` file. Also: a pseudo-language (`i18n::tests::set_pseudo`) goes through every tab to catch text that was not translated; switching language while running must give a picture identical to opening straight in that language (the `strata` cache contains text).
- Words banned from the English diagnosis sentences: "caused by", "culprit", "slowed down by".

## 11. Windows and macOS

`portable.rs` replaces `collect.rs` there and has the same methods: `new`, `tick`, `watch`, `detail`. It sits on the `sysinfo` crate, which is not a dependency of the Linux build. The file is also compiled into the Linux test build, so most of its logic is tested on every run of `cargo test`.

| Decision | Reason |
|---|---|
| An app is the outermost `.app` bundle on macOS and the program file on Windows. Anything else is grouped by name | Neither system has units. Parent processes do not work either: Explorer is the parent of nearly everything on Windows, `launchd` on macOS |
| `ProcKey.start` is Unix seconds there, clock ticks since boot on Linux | It only has to tell a process from a later one with the same PID |
| A process is scanned every other tick, like on Linux | One scan of all processes costs far more than the other readings |
| `measured(title)` in `model.rs` lists the numbers that only Linux gives, and columns, rows and pairs ask it | An empty column would look like a zero |
| No Waiting column in the history, no pressure section, no pressure sentence | There is no counterpart to PSI |
| On macOS memory in use is `used_memory()`, not `total - available_memory()` | macOS counts active pages as available |
| CPU limits on Windows are affinity masks, macOS has none | Job objects can cap a percentage, but only for processes put into the job, and that cannot be undone |
| Windows: TERM posts `WM_CLOSE` to the windows of the process | There are no signals. Programs can still ask to save |
| Windows: freezing uses `NtSuspendProcess`, and closing mach resumes everything it froze | It is not documented, but process tools have relied on it since Windows XP. Windows does not say which processes are suspended, so nobody could tell later |
| Windows: `conhost`, `msedgewebview2` and crash reporters belong to the program that started them | As apps of their own, ending "msedgewebview2" would empty the windows of unrelated programs |
| macOS: programs of the system (`/System/Library`, `/usr/libexec`) are locked as apps | One agent serves many apps. Single processes can still be ended in the Processes tab, after a question |
| CPU per process comes from the difference between two totals, not from `cpu_usage()` | On Windows the second reading of a process divides by the time since boot, so everything new showed near 0% |
| CPU time and memory of processes one may not open come from the list of the system: `NtQuerySystemInformation` on Windows, `/bin/ps` on macOS | Without them `WindowServer`, `mds` and every Windows service read as 0, and the line at the top would blame the wrong app. `ps` is setuid root, so it sees what mach cannot. It takes 34 ms on a virtual Mac with 463 processes, every other second |
| A GPU without a load reading is drawn like a sleeping one | 0% would be a made-up number. Most virtual machines have no reading |
| Free space of disks is read every 10 seconds, the traffic every second | macOS computes the free space on request, which is slow |
| Light or dark follows the system while running | winit reports it there, unlike on Linux |

Protected processes: the session list in `portable.rs` (`csrss`, `dwm`, `explorer`, `launchd`, `WindowServer` and so on), mach itself, and everything that belongs to another user.

GitHub Actions builds, tests and starts the program on all three systems for each push (`.github/workflows/ci.yml`). A tag that starts with `v` builds the packages and publishes a release (`release.yml`).
