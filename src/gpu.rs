//! Contract: docs/PLAN.md section 3.2.
//!
//! NVML through `dlopen` (signatures and layout from nvml.h API 13)
//! and i915 through sysfs. Read only, sets nothing on the GPU.

use crate::model::{Gpu, Pid, Str};
use std::collections::BTreeMap;
use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::mem;
use std::path::Path;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GpuProc {
    pub pid: Pid,
    pub util: f32, // % SM, average of the pid's new samples
    pub mem: u64,  // bytes
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Utilization {
    gpu: c_uint,
    memory: c_uint,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Memory {
    total: u64,
    free: u64,
    used: u64, // includes what the driver reserves for itself
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MemoryV2 {
    version: c_uint,
    total: u64,
    reserved: u64,
    free: u64,
    used: u64, // without reserved, matches `nvidia-smi`
}

/// `NVML_STRUCT_VERSION(Memory, 2)`.
const MEMORY_V2: c_uint = mem::size_of::<MemoryV2>() as c_uint | (2 << 24);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcessInfo {
    pid: c_uint,
    used_gpu_memory: u64,
    gpu_instance_id: c_uint,
    compute_instance_id: c_uint,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Sample {
    pid: c_uint,
    time_stamp: u64,
    sm_util: c_uint,
    mem_util: c_uint,
    enc_util: c_uint,
    dec_util: c_uint,
}

const SUCCESS: c_int = 0;
const INSUFFICIENT_SIZE: c_int = 7;
const TEMPERATURE_GPU: c_int = 0;
const CLOCK_GRAPHICS: c_int = 0;
/// Cap on the element count, in case the driver reports an absurd size.
const MAX_ITEMS: usize = 4096;

type Device = *mut c_void;
type Plain = unsafe extern "C" fn() -> c_int;
type GetCount = unsafe extern "C" fn(*mut c_uint) -> c_int;
type GetHandle = unsafe extern "C" fn(c_uint, *mut Device) -> c_int;
type GetName = unsafe extern "C" fn(Device, *mut c_char, c_uint) -> c_int;
type GetUtil = unsafe extern "C" fn(Device, *mut Utilization) -> c_int;
type GetMemory = unsafe extern "C" fn(Device, *mut Memory) -> c_int;
type GetMemoryV2 = unsafe extern "C" fn(Device, *mut MemoryV2) -> c_int;
type GetSensor = unsafe extern "C" fn(Device, c_int, *mut c_uint) -> c_int; // temperature and clocks
type GetPower = unsafe extern "C" fn(Device, *mut c_uint) -> c_int;
type GetProcUtil = unsafe extern "C" fn(Device, *mut Sample, *mut c_uint, u64) -> c_int;
type GetProcs = unsafe extern "C" fn(Device, *mut c_uint, *mut ProcessInfo) -> c_int;

/// # Safety
/// `lib` is a `dlopen` handle that is still open, `T` is a function
/// pointer type matching the signature of symbol `name`.
unsafe fn sym<T: Copy>(lib: *mut c_void, name: &CStr) -> Option<T> {
    const { assert!(mem::size_of::<T>() == mem::size_of::<*mut c_void>()) };
    // SAFETY: the handle is open and the name ends with NUL.
    let p = unsafe { libc::dlsym(lib, name.as_ptr()) };
    // SAFETY: p is not null, it has the same size as T, and the caller guarantees the signature.
    (!p.is_null()).then(|| unsafe { mem::transmute_copy::<*mut c_void, T>(&p) })
}

struct Card {
    dev: Device,
    name: Str,
    last_ts: u64, // baseline of the process samples already read, µs since the epoch
}

struct Calls {
    util: Option<GetUtil>,
    memory: Option<GetMemory>,
    memory_v2: Option<GetMemoryV2>,
    temp: Option<GetSensor>,
    power: Option<GetPower>,
    clock: Option<GetSensor>,
    proc_util: Option<GetProcUtil>,
    graphics: Option<GetProcs>,
    compute: Option<GetProcs>,
}

/// An NVML session, `drop` closes it. Do not open and close it often to save 20 MB: the library creates an eventfd on
/// every load and never closes it, so each cycle leaks one fd (measured over 200 cycles).
pub struct Nvml {
    lib: *mut c_void,
    shutdown: Plain,
    calls: Calls,
    cards: Vec<Card>,
}

impl Nvml {
    /// Wakes a sleeping card: call ONLY when [`asleep`] returns `false`.
    pub fn open() -> Option<Self> {
        // SAFETY: the library name ends with NUL.
        let lib = unsafe { libc::dlopen(c"libnvidia-ml.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if lib.is_null() {
            return None;
        }
        let nvml = Self::init(lib);
        if nvml.is_none() {
            // SAFETY: lib was just opened and nothing holds it yet (if init fails, `Self` is not built).
            unsafe { libc::dlclose(lib) };
        }
        let (mut nvml, count, handle) = nvml?;
        // From here `Drop` takes care of shutdown and dlclose on every exit path.
        let mut n = 0;
        // SAFETY: pointer to a local variable, NVML is initialised.
        if unsafe { count(&mut n) } != SUCCESS {
            return None;
        }
        // SAFETY: the signature matches nvml.h, lib is still open.
        let get_name: Option<GetName> = unsafe { sym(lib, c"nvmlDeviceGetName") };
        // Baseline 0 returns the driver's whole old buffer: a new (reopened) session would report past util as current.
        let last_ts = now_us().saturating_sub(2_000_000); // one busy tick of `due`
        for i in 0..n.min(64) {
            let mut dev: Device = std::ptr::null_mut();
            // SAFETY: pointer to a local variable.
            if unsafe { handle(i, &mut dev) } != SUCCESS {
                continue;
            }
            let mut buf = [0u8; 96]; // NVML_DEVICE_NAME_V2_BUFFER_SIZE
            let name = get_name
                // SAFETY: the buffer has the declared size, dev was just obtained from NVML.
                .filter(|f| unsafe { f(dev, buf.as_mut_ptr().cast(), buf.len() as c_uint) } == SUCCESS)
                .and_then(|_| CStr::from_bytes_until_nul(&buf).ok())
                .map_or_else(|| "NVIDIA GPU".into(), |c| Str::from(c.to_string_lossy().as_ref()));
            nvml.cards.push(Card { dev, name, last_ts });
        }
        (!nvml.cards.is_empty()).then_some(nvml)
    }

    fn init(lib: *mut c_void) -> Option<(Self, GetCount, GetHandle)> {
        // SAFETY: every type below is copied from nvml.h, lib is still open.
        unsafe {
            let init: Plain = sym(lib, c"nvmlInit_v2")?;
            let shutdown: Plain = sym(lib, c"nvmlShutdown")?;
            let count: GetCount = sym(lib, c"nvmlDeviceGetCount_v2")?;
            let handle: GetHandle = sym(lib, c"nvmlDeviceGetHandleByIndex_v2")?;
            let calls = Calls {
                util: sym(lib, c"nvmlDeviceGetUtilizationRates"),
                memory: sym(lib, c"nvmlDeviceGetMemoryInfo"),
                memory_v2: sym(lib, c"nvmlDeviceGetMemoryInfo_v2"),
                temp: sym(lib, c"nvmlDeviceGetTemperature"),
                power: sym(lib, c"nvmlDeviceGetPowerUsage"),
                clock: sym(lib, c"nvmlDeviceGetClockInfo"),
                proc_util: sym(lib, c"nvmlDeviceGetProcessUtilization"),
                graphics: sym(lib, c"nvmlDeviceGetGraphicsRunningProcesses_v3"),
                compute: sym(lib, c"nvmlDeviceGetComputeRunningProcesses_v3"),
            };
            (init() == SUCCESS).then(|| (Self { lib, shutdown, calls, cards: Vec::new() }, count, handle))
        }
    }

    /// Assume this wakes the card and resets its idle timer: call
    /// ONLY when [`asleep`] returns `false`, at the [`due`] pace.
    /// A card with no readable value at all (fallen off the bus) is not in the result.
    pub fn sample(&mut self) -> Vec<(Gpu, Vec<GpuProc>)> {
        let c = &self.calls;
        self.cards.iter_mut().filter_map(|card| sample_card(c, card)).collect()
    }
}

impl Drop for Nvml {
    fn drop(&mut self) {
        // SAFETY: init succeeded, each `Self` shuts down exactly once and
        // then dlcloses; no function pointer is called after that.
        unsafe {
            (self.shutdown)();
            libc::dlclose(self.lib);
        }
    }
}

/// Calls a function that returns a list. A buffer that is too small grows to the size NVML reports, at most 4 times.
/// A non-zero code (NOT_FOUND included: no new sample yet) gives an empty list.
fn list<T: Clone + Default>(mut call: impl FnMut(*mut T, *mut c_uint) -> c_int) -> Vec<T> {
    let mut cap = 128;
    for _ in 0..4 {
        let mut buf = vec![T::default(); cap];
        let mut n = cap as c_uint;
        match call(buf.as_mut_ptr(), &mut n) {
            SUCCESS => {
                buf.truncate(n as usize);
                return buf;
            }
            // Leave room for processes born between the two calls.
            INSUFFICIENT_SIZE if cap < MAX_ITEMS => cap = (n as usize).max(cap).saturating_add(32).min(MAX_ITEMS),
            _ => break,
        }
    }
    Vec::new()
}

fn sample_card(c: &Calls, card: &mut Card) -> Option<(Gpu, Vec<GpuProc>)> {
    let dev = card.dev;
    let util = c.util.and_then(|f| {
        let mut u = Utilization::default();
        // SAFETY: dev stays valid until shutdown, out has the right layout.
        (unsafe { f(dev, &mut u) } == SUCCESS).then_some(u.gpu.min(100) as f32)
    });
    let v2 = c.memory_v2.and_then(|f| {
        let mut m = MemoryV2 { version: MEMORY_V2, ..Default::default() };
        // SAFETY: out has the right layout and its version is set.
        (unsafe { f(dev, &mut m) } == SUCCESS).then_some((m.used, m.total))
    });
    let memory = v2.or_else(|| {
        let mut m = Memory::default();
        // SAFETY: out has the right layout.
        c.memory.filter(|f| unsafe { f(dev, &mut m) } == SUCCESS).map(|_| (m.used, m.total))
    });
    let sensor = |f: Option<GetSensor>, kind: c_int| {
        let mut v = 0;
        // SAFETY: out is a local u32, kind is a constant from nvml.h.
        f.filter(|f| unsafe { f(dev, kind, &mut v) } == SUCCESS).map(|_| v)
    };
    let temp = sensor(c.temp, TEMPERATURE_GPU).map(|t| t as f32);
    let mhz = sensor(c.clock, CLOCK_GRAPHICS).and_then(|m| u16::try_from(m).ok());
    let watts = c.power.and_then(|f| {
        let mut mw = 0;
        // SAFETY: out is a local u32.
        (unsafe { f(dev, &mut mw) } == SUCCESS).then_some(mw as f32 / 1000.0)
    });
    if util.is_none() && memory.is_none() && temp.is_none() && watts.is_none() {
        return None;
    }

    // If the system clock was set back, the old baseline is in the future and no sample would ever be "new" again.
    // On a card that just woke up, samples from before it slept
    // are not current; 20 seconds exceeds the slowest polling.
    let now = now_us();
    let since = card.last_ts.clamp(now.saturating_sub(20_000_000), now);
    // SAFETY: `list` passes a buffer of exactly `*n` elements.
    let samples = c.proc_util.map_or_else(Vec::new, |f| list(|p, n| unsafe { f(dev, p, n, since) }));
    card.last_ts = samples.iter().map(|s| s.time_stamp).fold(since, u64::max);
    let procs = |f: Option<GetProcs>| {
        // SAFETY: as above; this function takes its arguments in the order (dev, count, infos).
        f.map_or_else(Vec::new, |f| list(|p, n| unsafe { f(dev, n, p) }))
    };
    let (graphics, compute) = (procs(c.graphics), procs(c.compute));

    let (mem_used, mem_total) = memory.unwrap_or_default();
    let name = card.name.clone();
    let util = util.unwrap_or(0.0);
    let gpu = Gpu { name, nvidia: true, util, mem_used, mem_total, temp, watts, mhz, asleep: false };
    Some((gpu, merge(&samples, since, graphics.iter().chain(&compute))))
}

/// Merges by pid. Util is the mean of that pid's samples newer
/// than `since` (samples exist only while it runs on the GPU).
/// Memory takes the largest number: a process doing both graphics and compute is listed twice with the same number.
fn merge<'a>(samples: &[Sample], since: u64, infos: impl Iterator<Item = &'a ProcessInfo>) -> Vec<GpuProc> {
    let mut by_pid: BTreeMap<Pid, (u64, u32, u64)> = BTreeMap::new(); // (Σ util, number of samples, mem)
    let pid = |p: c_uint| Pid::try_from(p).ok().filter(|p| *p > 0);
    for s in samples.iter().filter(|s| s.time_stamp > since) {
        if let Some(p) = pid(s.pid) {
            let e = by_pid.entry(p).or_default();
            e.0 += u64::from(s.sm_util.min(100));
            e.1 += 1;
        }
    }
    for i in infos {
        if let Some(p) = pid(i.pid) {
            // u64::MAX is NVML_VALUE_NOT_AVAILABLE.
            let mem = if i.used_gpu_memory == u64::MAX { 0 } else { i.used_gpu_memory };
            let e = by_pid.entry(p).or_default();
            e.2 = e.2.max(mem);
        }
    }
    by_pid.into_iter().map(|(pid, (sum, n, mem))| GpuProc { pid, util: sum as f32 / n.max(1) as f32, mem }).collect()
}

fn now_us() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_micros() as u64)
}

fn num<T: FromStr>(p: &Path) -> Option<T> {
    std::fs::read_to_string(p).ok()?.trim().parse().ok()
}

/// The card is asleep (runtime suspend). Reading this file does not wake it; a missing file counts as awake.
pub fn asleep(root: &Path, card: &str) -> bool {
    let p = root.join("sys/class/drm").join(card).join("device/power/runtime_status");
    std::fs::read_to_string(p).is_ok_and(|s| s.trim() == "suspended")
}

/// Whether it is time to ask NVML. `idle_samples`: how many of the latest consecutive samples had util 0.
/// Every 2 seconds when busy; after 3 idle samples every 15 seconds so the card gets a chance to sleep.
pub fn due(idle_samples: u32, since_last_s: f64) -> bool {
    let every = if idle_samples >= 3 { 15.0 } else { 2.0 };
    // The collector thread's deadline is off by a few ms; without this slack 2 seconds would become 3.
    since_last_s >= every - 0.1
}

/// Intel GPU through i915: util = the share of the last `dt` seconds not spent in RC6. Util is 0 the first time.
/// A counter that goes backwards (wrap, after the machine slept) also gives 0, not 100, to avoid a false bottleneck.
// ponytail: i915 only, the `xe` driver returns None; add it when there is an xe machine to check the gtidle path on.
pub fn i915(root: &Path, card: &str, prev_rc6_ms: &mut Option<u64>, dt: f32) -> Option<Gpu> {
    let gt = root.join("sys/class/drm").join(card).join("gt/gt0");
    // With RC6 disabled the counter stands still and the formula would give a false 100%.
    let rc6 = num::<u64>(&gt.join("rc6_residency_ms")).filter(|_| num::<u32>(&gt.join("rc6_enable")) != Some(0));
    let prev = mem::replace(prev_rc6_ms, rc6);
    let rc6 = rc6?;
    let util = match prev.and_then(|p| rc6.checked_sub(p)) {
        Some(d) if dt > 0.0 && dt.is_finite() => {
            (100.0 * (1.0 - d as f64 / (f64::from(dt) * 1000.0))).clamp(0.0, 100.0)
        }
        _ => 0.0,
    };
    Some(Gpu {
        name: "Intel GPU".into(),
        util: util as f32,
        mhz: num(&gt.join("rps_act_freq_mhz")),
        ..Default::default()
    })
}

/// One card in `/sys/class/drm`.
#[derive(Debug, PartialEq)]
pub struct DrmCard {
    pub dir: String,  // "card0"
    pub pdev: String, // PCI address, matches `drm-pdev` in fdinfo
    pub nvidia: bool,
}

/// NVIDIA and Intel cards, by card number so the order does not change between ticks.
pub fn cards(root: &Path) -> Vec<DrmCard> {
    let base = root.join("sys/class/drm");
    let mut found: Vec<(u32, DrmCard)> = std::fs::read_dir(&base)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let dir = e.file_name().into_string().ok()?;
            // "card0-eDP-1" is a display connector, not a card.
            let n = dir.strip_prefix("card")?.parse().ok()?;
            let link = |p: &str| {
                let to = std::fs::read_link(e.path().join(p)).ok()?;
                Some(to.file_name()?.to_str()?.to_string())
            };
            let nvidia = match link("device/driver")?.as_str() {
                "nvidia" => true,
                "i915" | "xe" => false,
                _ => return None,
            };
            Some((n, DrmCard { pdev: link("device").unwrap_or_default(), dir, nvidia }))
        })
        .collect();
    found.sort_by_key(|c| c.0);
    found.into_iter().map(|c| c.1).collect()
}

/// The GPU a process is using on one card. `card`: index into the card list.
#[derive(Clone, Debug, PartialEq)]
pub struct GpuUse {
    pub card: usize,
    pub pid: Pid,
    pub util: f32,
    pub mem: u64,
}

/// Every card and the schedule for asking them. Lives in the collector thread because `Nvml` is not `Send`.
pub struct Gpus {
    root: std::path::PathBuf,
    /// NVML always asks the real machine, so it is used only when `root` is "/".
    live: bool,
    pub cards: Vec<DrmCard>,
    next_look: f64,
    rc6: Vec<Option<u64>>,
    nvml: Option<Nvml>,
    /// If opening NVML fails, wait this long before trying again.
    open_at: f64,
    polled: Option<f64>,
    idle: u32,
    /// The latest NVML sample, kept between two queries.
    last: Vec<(Gpu, Vec<GpuProc>)>,
    asleep: bool,
}

impl Gpus {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            live: root == Path::new("/"),
            cards: Vec::new(),
            next_look: f64::NEG_INFINITY,
            rc6: Vec::new(),
            nvml: None,
            open_at: f64::NEG_INFINITY,
            polled: None,
            idle: 0,
            last: Vec::new(),
            asleep: false,
        }
    }

    /// One row per readable card, in card order. `dt`: seconds since the previous call, 0 after a gap.
    pub fn tick(&mut self, mono: f64, dt: f32) -> Vec<Gpu> {
        let live = self.live;
        let mut open_at = self.open_at;
        let rows = self.tick_with(mono, dt, |nvml| {
            if nvml.is_none() && live && mono >= open_at {
                *nvml = Nvml::open();
                if nvml.is_none() {
                    open_at = mono + 60.0;
                }
            }
            let got = nvml.as_mut().map(Nvml::sample);
            // No card answered: the handle is dead (card fallen off the bus, driver reloaded). Reopen later.
            if got.as_ref().is_some_and(Vec::is_empty) {
                *nvml = None;
                open_at = mono + 60.0;
            }
            got
        });
        self.open_at = open_at;
        rows
    }

    /// `poll` is the ONLY place allowed to touch NVML: called only
    /// when every NVIDIA card is awake and its turn has come.
    fn tick_with(
        &mut self,
        mono: f64,
        dt: f32,
        poll: impl FnOnce(&mut Option<Nvml>) -> Option<Vec<(Gpu, Vec<GpuProc>)>>,
    ) -> Vec<Gpu> {
        if self.cards.is_empty() && mono >= self.next_look {
            self.next_look = mono + 60.0;
            self.cards = cards(&self.root);
            self.rc6 = vec![None; self.cards.len()];
        }
        let mut nvidia = self.cards.iter().filter(|c| c.nvidia).peekable();
        let has_nvidia = nvidia.peek().is_some();
        // ponytail: `sample` asks every card, so one sleeping card means
        // no card is asked. Machines with several NVIDIA cards
        // need per-card polling.
        self.asleep = nvidia.any(|c| asleep(&self.root, &c.dir));
        if self.asleep {
            // Keep the handle: the card can sleep while it is open, so it blocks nothing.
            self.polled = None;
            // Ask once right after it wakes; if it is still idle, back off at once so it can sleep again.
            self.idle = 3;
        } else if has_nvidia && self.polled.is_none_or(|t| due(self.idle, mono - t)) {
            self.polled = Some(mono);
            if let Some(got) = poll(&mut self.nvml) {
                let idle = got.iter().all(|g| g.0.util <= 0.0);
                self.idle = if idle { self.idle.saturating_add(1) } else { 0 };
                self.last = got;
            }
        }
        let mut out = Vec::new();
        let mut k = 0;
        for (card, rc6) in self.cards.iter().zip(&mut self.rc6) {
            if !card.nvidia {
                out.extend(i915(&self.root, &card.dir, rc6, dt));
                continue;
            }
            // ponytail: NVML numbers by PCI, here it is by card number.
            // With two or more NVIDIA cards the names may get swapped.
            let last = self.last.get(k).map(|l| &l.0);
            k += 1;
            if self.asleep {
                out.push(Gpu {
                    name: last.map_or_else(|| "NVIDIA GPU".into(), |g| g.name.clone()),
                    nvidia: true,
                    mem_total: last.map_or(0, |g| g.mem_total),
                    asleep: true,
                    ..Default::default()
                });
            } else {
                out.extend(last.cloned());
            }
        }
        out
    }

    /// Processes using an NVIDIA card according to the latest sample.
    pub fn nvidia_uses(&self) -> Vec<GpuUse> {
        if self.asleep {
            return Vec::new();
        }
        let slots = self.cards.iter().enumerate().filter(|c| c.1.nvidia);
        let used = slots.zip(&self.last).flat_map(|((card, _), (_, procs))| {
            procs.iter().map(move |p| GpuUse { card, pid: p.pid, util: p.util, mem: p.mem })
        });
        used.collect()
    }
}

/// `(drm-pdev, drm-client-id, Σ engine ns)` from the fdinfo of one Intel card fd. None for other cards.
pub fn intel_client(s: &str) -> Option<(&str, u32, u64)> {
    let field = |key: &str| s.lines().find_map(|l| l.strip_prefix(key)).map(str::trim);
    if !matches!(field("drm-driver:")?, "i915" | "xe") {
        return None;
    }
    let (client, ns) = parse_fdinfo(s)?;
    Some((field("drm-pdev:").unwrap_or(""), client, ns))
}

/// `(drm-client-id, Σ drm-engine-* in ns)` from the content of one fdinfo file.
pub fn parse_fdinfo(s: &str) -> Option<(u32, u64)> {
    let mut client = None;
    let mut ns = 0u64;
    for (key, value) in s.lines().filter_map(|l| l.split_once(':')) {
        if key == "drm-client-id" {
            client = value.trim().parse().ok();
        } else if key.starts_with("drm-engine-") && !key.starts_with("drm-engine-capacity-") {
            let v = value.trim().strip_suffix(" ns").and_then(|v| v.trim().parse().ok());
            ns = ns.saturating_add(v.unwrap_or(0));
        }
    }
    Some((client?, ns))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};
    use std::path::PathBuf;
    use std::time::Instant;

    #[test]
    fn layout_matches_nvml_h() {
        assert_eq!((size_of::<Utilization>(), offset_of!(Utilization, memory)), (8, 4));
        assert_eq!(size_of::<Memory>(), 24);
        assert_eq!((offset_of!(Memory, free), offset_of!(Memory, used)), (8, 16));
        assert_eq!(size_of::<MemoryV2>(), 40);
        assert_eq!(
            [
                offset_of!(MemoryV2, total),
                offset_of!(MemoryV2, reserved),
                offset_of!(MemoryV2, free),
                offset_of!(MemoryV2, used)
            ],
            [8, 16, 24, 32]
        );
        assert_eq!(MEMORY_V2, 0x0200_0028);
        assert_eq!(size_of::<ProcessInfo>(), 24);
        assert_eq!(
            [
                offset_of!(ProcessInfo, used_gpu_memory),
                offset_of!(ProcessInfo, gpu_instance_id),
                offset_of!(ProcessInfo, compute_instance_id)
            ],
            [8, 16, 20]
        );
        assert_eq!(size_of::<Sample>(), 32);
        assert_eq!(
            [
                offset_of!(Sample, time_stamp),
                offset_of!(Sample, sm_util),
                offset_of!(Sample, mem_util),
                offset_of!(Sample, enc_util),
                offset_of!(Sample, dec_util)
            ],
            [8, 16, 20, 24, 28]
        );
    }

    #[test]
    fn fdinfo_sums_engines_without_capacity() {
        // Follows the kernel's drm-usage-stats format.
        let doc = "pos:\t0\nflags:\t0100002\ndrm-driver:\ti915\ndrm-client-id:\t7\n\
                   drm-engine-render:\t9288864723 ns\ndrm-engine-copy:\t2035071108 ns\n\
                   drm-engine-video:\t0 ns\ndrm-engine-capacity-video:\t2\ndrm-engine-video-enhance:\t0 ns\n";
        assert_eq!(parse_fdinfo(doc), Some((7, 11_323_935_831)));
        // The real i915 format with the numbers replaced by hand; memory regions are not added in.
        let real = "mnt_id:\t41\ndrm-driver:\ti915\ndrm-client-id:\t12\ndrm-pdev:\t0000:00:02.0\n\
                    drm-total-system0:\t512 KiB\ndrm-engine-render:\t100 ns\ndrm-engine-copy:\t20 ns\n\
                    drm-engine-video:\t3 ns\ndrm-engine-capacity-video:\t2\ndrm-engine-video-enhance:\t4 ns\n";
        assert_eq!(parse_fdinfo(real), Some((12, 127)));
        assert_eq!(parse_fdinfo("drm-engine-render:\t5 ns\n"), None);
        assert_eq!(parse_fdinfo("drm-client-id:\t3\n"), Some((3, 0)));
        assert_eq!(parse_fdinfo("drm-client-id:\tx\n"), None);
        let huge = "drm-client-id: 1\ndrm-engine-a: 18446744073709551615 ns\ndrm-engine-b: 5 ns\ndrm-engine-c: zz ns";
        assert_eq!(parse_fdinfo(huge), Some((1, u64::MAX)));
    }

    #[test]
    fn merge_processes() {
        let s = |pid, time_stamp, sm_util| Sample { pid, time_stamp, sm_util, ..Default::default() };
        let i = |pid, used_gpu_memory| ProcessInfo { pid, used_gpu_memory, ..Default::default() };
        // pid 5: two new samples (10 and 30) and one old one. pid 0 and the old sample of pid 8 are dropped.
        let samples = [s(5, 101, 10), s(5, 102, 30), s(5, 100, 90), s(8, 50, 40), s(0, 200, 50), s(9, 103, 7)];
        let infos = [i(5, 1000), i(6, u64::MAX), i(5, 700), i(0, 3), i(u32::MAX, 3)];
        let got = merge(&samples, 100, infos.iter());
        let want = [(5, 20.0, 1000), (6, 0.0, 0), (9, 7.0, 0)].map(|(pid, util, mem)| GpuProc { pid, util, mem });
        assert_eq!(got, want);
    }

    #[test]
    fn list_grows_then_gives_up() {
        let mut calls = 0;
        let got: Vec<u32> = list(|p: *mut u32, n| {
            calls += 1;
            // SAFETY: `list` passes a buffer of exactly `*n` elements.
            unsafe {
                if *n < 300 {
                    *n = 300;
                    return INSUFFICIENT_SIZE;
                }
                *p = 42;
                *n = 1;
            }
            SUCCESS
        });
        assert_eq!((got, calls), (vec![42], 2));
        calls = 0;
        let got: Vec<u32> = list(|_, _| {
            calls += 1;
            INSUFFICIENT_SIZE
        });
        assert_eq!((got.len(), calls), (0, 4));
        assert!(list::<u32>(|_, _| 6).is_empty());
    }

    #[test]
    fn polling_rate() {
        assert!(!due(0, 1.0));
        assert!(due(0, 1.997));
        assert!(due(2, 2.0));
        assert!(!due(3, 2.0));
        assert!(!due(3, 14.0));
        assert!(due(3, 14.996));
    }

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    impl Tmp {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("mach-gpu-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            Tmp(p)
        }
        fn write(&self, rel: &str, s: &str) {
            let p = self.0.join("sys/class/drm/card1").join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, s).unwrap();
        }
    }

    #[test]
    fn i915_from_rc6() {
        let t = Tmp::new("rc6");
        let mut prev = None;
        assert!(i915(&t.0, "card1", &mut prev, 1.0).is_none());
        t.write("gt/gt0/rps_act_freq_mhz", "950\n");
        let mut step = |rc6: u64, dt: f32| {
            t.write("gt/gt0/rc6_residency_ms", &format!("{rc6}\n"));
            i915(&t.0, "card1", &mut prev, dt).unwrap()
        };
        let g = step(5000, 1.0);
        assert_eq!((g.util, g.mhz, g.nvidia, &*g.name), (0.0, Some(950), false, "Intel GPU"));
        assert_eq!(step(5750, 1.0).util, 25.0); // asleep 750 ms out of 1 s
        assert_eq!(step(6750, 2.0).util, 50.0);
        assert_eq!(step(100, 1.0).util, 0.0); // counter goes backwards
        assert_eq!(step(9100, 1.0).util, 0.0); // asleep 9 s out of 1 s: clamped
        assert_eq!(step(9100, 1.0).util, 100.0);
        assert_eq!(step(9200, 0.0).util, 0.0);
        t.write("gt/gt0/rc6_enable", "0\n");
        assert!(i915(&t.0, "card1", &mut prev, 1.0).is_none());
        assert_eq!(prev, None);
    }

    #[test]
    fn asleep_only_when_suspended() {
        let t = Tmp::new("pm");
        assert!(!asleep(&t.0, "card1"));
        t.write("device/power/runtime_status", "suspended\n");
        assert!(asleep(&t.0, "card1"));
        t.write("device/power/runtime_status", "active\n");
        assert!(!asleep(&t.0, "card1"));
    }

    /// Must be checked before `dlopen` and `nvidia-smi` because both wake the card.
    fn awake_nvidia() -> bool {
        let root = Path::new("/");
        std::fs::read_dir("/sys/class/drm").into_iter().flatten().flatten().any(|e| {
            let card = e.file_name().to_string_lossy().into_owned();
            std::fs::read_link(e.path().join("device/driver")).is_ok_and(|d| d.ends_with("nvidia"))
                && !asleep(root, &card)
        })
    }

    #[test]
    #[ignore = "reads the real GPU"]
    fn live_nvml() {
        if !awake_nvidia() {
            return eprintln!("skipped: no NVIDIA card is awake");
        }
        let t = Instant::now();
        let Some(mut nvml) = Nvml::open() else { return eprintln!("skipped: could not open NVML") };
        eprintln!("open {:?}", t.elapsed());
        for round in 0..3 {
            let t = Instant::now();
            let got = nvml.sample();
            eprintln!("sample #{round} {:?}", t.elapsed());
            let smi = std::process::Command::new("nvidia-smi")
                .args([
                    "--query-gpu=utilization.gpu,memory.used,temperature.gpu,power.draw",
                    "--format=csv,noheader,nounits",
                ])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
            assert!(!got.is_empty());
            for (i, (g, procs)) in got.iter().enumerate() {
                let mib = g.mem_used >> 20;
                eprintln!(
                    "{}: util {}% mem {mib}/{} MiB {:?}°C {:?} W {:?} MHz, {} process (util>0: {}, mem>0: {})",
                    g.name,
                    g.util,
                    g.mem_total >> 20,
                    g.temp,
                    g.watts,
                    g.mhz,
                    procs.len(),
                    procs.iter().filter(|p| p.util > 0.0).count(),
                    procs.iter().filter(|p| p.mem > 0).count(),
                );
                if let Some(line) = smi.as_deref().and_then(|s| s.lines().nth(i)) {
                    eprintln!("  nvidia-smi (util, MiB, °C, W): {line}");
                    if let Some(want) = line.split(',').nth(1).and_then(|v| v.trim().parse::<f64>().ok()) {
                        assert!((mib as f64 - want).abs() <= want * 0.05, "memory is off: {mib} vs {want}");
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        drop(nvml);
        let t = Instant::now();
        assert!(Nvml::open().is_some());
        eprintln!("reopened then closed {:?}", t.elapsed());
    }

    #[test]
    #[ignore = "reads the real GPU"]
    fn live_i915() {
        let root = Path::new("/");
        for card in ["card0", "card1", "card2"] {
            let mut prev = None;
            if i915(root, card, &mut prev, 1.0).is_none() {
                continue;
            }
            let t = Instant::now();
            std::thread::sleep(std::time::Duration::from_secs(1));
            let g = i915(root, card, &mut prev, t.elapsed().as_secs_f32()).unwrap();
            eprintln!("{card}: util {:.1}% {:?} MHz", g.util, g.mhz);
        }
    }

    #[test]
    fn intel_client_checks_the_driver() {
        let text = |driver: &str| {
            format!(
                "pos:\t0\ndrm-driver:\t{driver}\ndrm-client-id:\t12\ndrm-pdev:\t0000:00:02.0\ndrm-engine-render:\t100 ns\n"
            )
        };
        assert_eq!(intel_client(&text("i915")), Some(("0000:00:02.0", 12, 100)));
        assert_eq!(intel_client(&text("nvidia-drm")), None);
        assert_eq!(intel_client("pos:\t0\n"), None);
    }

    /// A tree with an NVIDIA card0 and an Intel card1.
    fn two_cards(name: &str) -> Tmp {
        let t = Tmp::new(name);
        for (card, driver, pdev) in [("card0", "nvidia", "0000:01:00.0"), ("card1", "i915", "0000:00:02.0")] {
            let dev = t.0.join("devices").join(pdev);
            std::fs::create_dir_all(dev.join("power")).unwrap();
            let dir = t.0.join("sys/class/drm").join(card);
            std::fs::create_dir_all(&dir).unwrap();
            std::os::unix::fs::symlink(&dev, dir.join("device")).unwrap();
            std::os::unix::fs::symlink(format!("../drivers/{driver}"), dev.join("driver")).unwrap();
        }
        // Display connectors and unknown drivers are not cards.
        std::fs::create_dir_all(t.0.join("sys/class/drm/card0-eDP-1")).unwrap();
        std::fs::create_dir_all(t.0.join("sys/class/drm/card2/device")).unwrap();
        t.write("gt/gt0/rc6_residency_ms", "0\n");
        t
    }

    fn power(t: &Tmp, state: &str) {
        std::fs::write(t.0.join("sys/class/drm/card0/device/power/runtime_status"), state).unwrap();
    }

    #[test]
    fn sleeping_card_is_never_polled() {
        let t = two_cards("sleep");
        let found: Vec<(String, String, bool)> = cards(&t.0).into_iter().map(|c| (c.dir, c.pdev, c.nvidia)).collect();
        let card = |d: &str, p: &str, n| (d.to_string(), p.to_string(), n);
        assert_eq!(found, [card("card0", "0000:01:00.0", true), card("card1", "0000:00:02.0", false)]);

        power(&t, "suspended");
        let mut g = Gpus::new(&t.0);
        let names =
            |v: &[Gpu]| v.iter().map(|g| (g.name.to_string(), g.asleep, g.util, g.mem_total)).collect::<Vec<_>>();
        let rows = g.tick_with(0.0, 0.0, |_| panic!("the card is asleep"));
        assert_eq!(names(&rows), [("NVIDIA GPU".into(), true, 0.0, 0), ("Intel GPU".into(), false, 0.0, 0)]);

        // Awake: asked at once, the sample has name, VRAM and processes.
        power(&t, "active");
        let sample = |util| {
            let gpu = Gpu {
                name: "RTX".into(),
                nvidia: true,
                util,
                mem_total: 8 << 30,
                mem_used: 1 << 30,
                ..Default::default()
            };
            Some(vec![(gpu, vec![GpuProc { pid: 7, util, mem: 100 }])])
        };
        let rows = g.tick_with(2.0, 1.0, |_| sample(40.0));
        assert_eq!(names(&rows), [("RTX".into(), false, 40.0, 8 << 30), ("Intel GPU".into(), false, 100.0, 0)]);
        assert_eq!(g.nvidia_uses(), [GpuUse { card: 0, pid: 7, util: 40.0, mem: 100 }]);
        // Not its turn yet: the old numbers stay.
        let rows = g.tick_with(3.0, 1.0, |_| panic!("not its turn yet"));
        assert_eq!(rows[0].util, 40.0);

        // Asleep again: name and total VRAM stay, no processes, not asked.
        power(&t, "suspended");
        let rows = g.tick_with(100.0, 1.0, |_| panic!("the card is asleep"));
        assert_eq!(names(&rows)[0], ("RTX".into(), true, 0.0, 8 << 30));
        assert_eq!((rows[0].mem_used, g.nvidia_uses().len()), (0, 0));

        // Awake but idle: one sample backs off to 15 s right away.
        power(&t, "active");
        g.tick_with(101.0, 1.0, |_| sample(0.0));
        g.tick_with(115.0, 1.0, |_| panic!("an idle card must be left alone for 15 s"));
        let mut asked = false;
        g.tick_with(116.0, 1.0, |_| {
            asked = true;
            sample(0.0)
        });
        assert!(asked);
    }

    #[test]
    fn no_cards_looks_again_after_a_minute() {
        let t = Tmp::new("none");
        let mut g = Gpus::new(&t.0);
        assert!(g.tick_with(0.0, 0.0, |_| panic!("there is no card")).is_empty());
        t.write("gt/gt0/rc6_residency_ms", "0\n");
        std::fs::create_dir_all(t.0.join("sys/class/drm/card1/device")).unwrap();
        std::os::unix::fs::symlink("../i915", t.0.join("sys/class/drm/card1/device/driver")).unwrap();
        assert!(g.tick_with(59.0, 1.0, |_| None).is_empty());
        assert_eq!(g.tick_with(60.0, 1.0, |_| None).len(), 1);
    }
}
