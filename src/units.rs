//! Groups processes into apps by cgroup unit and reads the numbers of each unit.
//! Contract: docs/PLAN.md section 4 (the "per unit" lines) and section 5.

use crate::apps::{AppId, KERNEL, Namer, OUTSIDE, classify, guard};
use crate::collect::parse_psi;
use crate::model::*;
use crate::procs::{affinity, at, intern, read_into};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// An idle unit has its counters read only once every this many medium ticks.
const IDLE_EVERY: u64 = 4;
const SHELLS: [&str; 10] = ["sh", "bash", "zsh", "fish", "dash", "tmux", "tmux: server", "login", "su", "sudo"];
/// Container infrastructure processes: do not name the app after them if there is another process.
const INFRA: [&str; 5] = ["conmon", "catatonit", "podman-init", "tini", "dumb-init"];

/// Main command candidate, smaller wins: (empty comm, in a container side unit, infrastructure, shell, start, pid).
type Rank = (bool, bool, bool, bool, u64, Pid);

#[derive(Default)]
struct Sum {
    n: u32,
    cpu: f32,
    mem: u64,
    io_r: f32,
    io_w: f32,
    io_ok: u32,
    /// Some process just used CPU, is waiting to run or is waiting for the disk.
    busy: bool,
    main: Option<(Rank, Str)>,
    /// The number of CPUs the widest process may run on.
    cores: u16,
}

impl Sum {
    fn add(&mut self, p: &Proc) {
        self.n += 1;
        self.cpu += p.cpu;
        self.mem = self.mem.saturating_add(p.mem);
        self.io_r += p.io_r;
        self.io_w += p.io_w;
        self.io_ok += u32::from(p.io_ok);
        self.busy |= p.cpu > 0.0 || p.state == b'R' || p.state == b'D';
    }

    fn offer(&mut self, rank: Rank, comm: &Str) {
        if self.main.as_ref().is_none_or(|m| rank < m.0) {
            self.main = Some((rank, comm.clone()));
        }
    }
}

struct Node {
    seen: u64,
    unit: Unit,
    base_key: Str,
    base_name: String,
    kind: AppKind,
    by_command: bool,
    /// conmon or healthcheck: belongs to the container but is not what the container runs.
    helper: bool,
    /// false for slices and user@: their counters include units of other apps below, so sum by process instead.
    counts_own: bool,
    guard: Guard,
    /// `<cgroup directory>/x`, the file name is swapped in place.
    path: PathBuf,
    fresh: bool,
    /// When the counters were last read. Idle units are read sparsely, so a rate must divide by exactly this interval.
    read_at: f64,
    /// Phase offset so that idle units do not all land on one tick.
    phase: u64,
    /// Process count of the previous medium tick.
    n_procs: u32,
    cpu_prev: Option<(u64, u64)>, // (usage_usec, throttled_usec)
    io_prev: Option<(u64, u64)>,
    // Of this medium tick.
    sum: Sum,
    cpu_rate: Option<f32>,
    io_rate: Option<(f32, f32)>,
    throttled: f32,
    // Of the slow tick.
    swap: u64,
    quota: Option<f32>,
    frozen: bool,
    psi: [f32; 3],
}

/// Strings and unit arrays reused across ticks, so history does not hold 1,800 copies.
struct Cached {
    seen: u64,
    key: Str,
    name: Str,
    units: Arc<[Unit]>,
}

pub struct Units {
    /// In a test's fake tree the pids are different processes on the real machine.
    live: bool,
    cg_root: PathBuf,
    block: PathBuf,
    own_cg: Option<String>,
    uid: u32,
    namer: Namer,
    buf: Box<[u8]>,
    /// `maj:min` of dm, zram, loop, ram: the same set diskstats leaves out, counting them would double the I/O.
    skip_dev: HashSet<String>,
    /// A process's cgroup path → unit path, to avoid classifying again every tick.
    paths: HashMap<Str, (u64, Str)>,
    nodes: HashMap<Str, Node>,
    cached: HashMap<Str, Cached>,
    /// (key, name) of the two apps without a unit, allocated once.
    loose: [(Str, Str); 2],
    n: u64,
    /// When the last scan was, to know whether a unit was skipped for any tick.
    last_mono: f64,
}

impl Units {
    pub fn new(root: &Path) -> Self {
        let home = std::env::var("HOME").unwrap_or_default();
        let dirs = [
            root.join(home.trim_start_matches('/')).join(".local/share/applications"),
            root.join(home.trim_start_matches('/')).join(".local/share/flatpak/exports/share/applications"),
            root.join("usr/local/share/applications"),
            root.join("usr/share/applications"),
            root.join("var/lib/flatpak/exports/share/applications"),
            root.join("var/lib/snapd/desktop/applications"),
        ];
        let own_cg = fs::read_to_string(root.join("proc/self/cgroup"))
            .ok()
            .and_then(|t| t.lines().find_map(|l| l.strip_prefix("0::")).map(str::to_string));
        let mut u = Self {
            live: root == Path::new("/"),
            cg_root: root.join("sys/fs/cgroup"),
            block: root.join("sys/block"),
            own_cg,
            // SAFETY: getuid cannot fail.
            uid: unsafe { libc::getuid() },
            namer: Namer::new(dirs.into()),
            buf: vec![0; 65536].into(),
            skip_dev: HashSet::new(),
            paths: HashMap::new(),
            nodes: HashMap::new(),
            cached: HashMap::new(),
            loose: [("kernel".into(), KERNEL.into()), ("other".into(), OUTSIDE.into())],
            n: 0,
            last_mono: 0.0,
        };
        u.read_devs();
        u
    }

    fn read_devs(&mut self) {
        self.skip_dev.clear();
        for e in fs::read_dir(&self.block).into_iter().flatten().flatten() {
            let name = e.file_name();
            let virt = name
                .to_str()
                .is_some_and(|n| ["dm-", "zram", "loop", "ram"].iter().chain(&STACKED).any(|p| n.starts_with(p)));
            if virt && let Ok(dev) = fs::read_to_string(e.path().join("dev")) {
                self.skip_dev.insert(dev.trim().to_string());
            }
        }
    }

    /// A slow tick that falls on a tick without a process scan only reads into the cache; `apps` changes on the next
    /// medium tick so that `procs` and `apps` always swap their Arcs together.
    pub fn refresh_slow(&mut self, psi: &Pressure) {
        self.read_devs();
        for node in self.nodes.values_mut() {
            read_slow(node, psi, &mut self.buf);
        }
    }

    /// Call right after each process scan. `cgs[i]` is the cgroup path of `procs[i]`. Writes the final key into
    /// `Proc.app` and returns the app list sorted by key. `gap`: only take a new baseline.
    #[allow(clippy::too_many_arguments)] // exactly what one scan tick has
    pub fn group(
        &mut self,
        mono: f64,
        gap: bool,
        slow: bool,
        ncpu: usize,
        psi: &Pressure,
        procs: &mut [Proc],
        cgs: &[Str],
    ) -> Arc<[App]> {
        // The interval between two medium ticks, not `Snapshot.dt`.
        let last = std::mem::replace(&mut self.last_mono, mono);
        let span = Some(mono - last).filter(|d| !gap && *d > 0.0);
        self.n += 1;
        let n = self.n;
        if slow {
            self.read_devs();
        }
        let [(kernel_key, kernel_name), (other_key, other_name)] = self.loose.clone();
        let (mut kernel, mut other) = (Sum::default(), Sum::default());

        // PID 1 carries the machine default (isolcpus, systemd's CPUAffinity=): only narrower than that means limited.
        let all_cores = if self.live { affinity(1) } else { 0 };

        // Pass 1: processes into units. `p.app` temporarily holds the unit path (starts with '/', so it
        // does not clash with app keys).
        for (p, cg) in procs.iter_mut().zip(cgs) {
            let ucg = match self.paths.get_mut(cg) {
                Some(e) => {
                    e.0 = n;
                    Some(e.1.clone())
                }
                // The root cgroup depends on pid and ppid, so it is not cached.
                None if cg.len() <= 1 => None,
                None => {
                    let id = classify(cg, p.key.pid, p.ppid);
                    id.unit.clone().map(|unit| {
                        let ucg = unit.cg.clone();
                        self.paths.insert(cg.clone(), (n, ucg.clone()));
                        if !self.nodes.contains_key(&ucg) {
                            let node = self.node(id, unit);
                            self.nodes.insert(ucg.clone(), node);
                        }
                        ucg
                    })
                }
            };
            let Some((ucg, node)) = ucg.and_then(|u| self.nodes.get_mut(&u).map(|node| (u, node))) else {
                let (sum, key) =
                    if p.key.pid == 2 || p.ppid == 2 { (&mut kernel, &kernel_key) } else { (&mut other, &other_key) };
                sum.add(p);
                p.app = key.clone();
                continue;
            };
            if node.seen != n {
                node.seen = n;
                node.sum = Sum::default();
            }
            node.sum.add(p);
            // A zombie keeps its old affinity and nobody can change it: counting it would make a limited app look free.
            if all_cores > 0 && p.state != b'Z' {
                node.sum.cores = node.sum.cores.max(affinity(p.key.pid));
            }
            if node.by_command {
                let comm: &str = &p.name;
                let rank = (
                    comm.trim().is_empty(),
                    node.helper,
                    node.kind == AppKind::Container && INFRA.contains(&comm),
                    SHELLS.contains(&comm),
                    p.key.start,
                    p.key.pid,
                );
                node.sum.offer(rank, &p.name);
            }
            p.app = ucg;
        }
        self.paths.retain(|_, e| e.0 == n);
        self.nodes.retain(|_, node| node.seen == n);

        // Pass 2: read the numbers of each unit, group by app key.
        let mut groups: BTreeMap<String, Vec<Str>> = BTreeMap::new();
        for (ucg, node) in &mut self.nodes {
            // ponytail: a unit that is asleep and only spawns short-lived processes is noticed up to IDLE_EVERY ticks
            // late, and that tick shows the average over the whole unread stretch. Keep fds and pread if every unit
            // must be read each tick.
            let busy = node.sum.busy
                || node.sum.n != node.n_procs
                || node.cpu_rate.is_some_and(|c| c >= 0.5)
                || node.io_rate.is_some_and(|(r, w)| r > 0.0 || w > 0.0);
            node.n_procs = node.sum.n;
            if node.fresh || gap || busy || (n + node.phase).is_multiple_of(IDLE_EVERY) {
                let dt = mono - std::mem::replace(&mut node.read_at, mono);
                let dt = (span.is_some() && !node.fresh && dt > 0.0).then_some(dt);
                read_counters(node, dt, ncpu, &self.skip_dev, &mut self.buf);
            } else {
                // The old baseline stays: the next read is computed over the whole stretch since it.
                node.cpu_rate = node.cpu_rate.map(|_| 0.0);
                node.io_rate = node.io_rate.map(|_| (0.0, 0.0));
                node.throttled = 0.0;
            }
            // A new unit reads the slow part right away, without waiting for the next slow tick.
            if slow || node.fresh {
                read_slow(node, psi, &mut self.buf);
                node.fresh = false;
            }
            let key = match (&node.sum.main, node.kind) {
                (Some((_, comm)), AppKind::Command) => format!("cmd:{}", clean(comm)),
                _ => node.base_key.to_string(),
            };
            groups.entry(key).or_default().push(ucg.clone());
        }

        // Chrome runs two units with two different ids (the launcher's `google-chrome`, its own `com.google.Chrome`).
        // With the same display name the user sees one app: merge into the key that comes first.
        let mut by_name: HashMap<String, String> = HashMap::new();
        let mut merged: Vec<(String, String)> = Vec::new();
        for (key, ucgs) in &groups {
            let Some(node) = ucgs.first().and_then(|u| self.nodes.get(u)) else { continue };
            if node.kind == AppKind::Desktop
                && let Some(name) = self.namer.desktop(&node.base_name)
            {
                match by_name.get(&name) {
                    Some(into) => merged.push((key.clone(), into.clone())),
                    None => _ = by_name.insert(name, key.clone()),
                }
            }
        }
        for (from, into) in merged {
            let more = groups.remove(&from).unwrap_or_default();
            groups.entry(into).or_default().extend(more);
        }

        // Pass 3: build the Apps.
        let mut apps = Vec::with_capacity(groups.len() + 2);
        let mut key_of: HashMap<Str, Str> = HashMap::with_capacity(self.nodes.len());
        for (key, mut ucgs) in groups {
            ucgs.sort_unstable();
            let nodes: Vec<&Node> = ucgs.iter().filter_map(|u| self.nodes.get(u)).collect();
            let Some(first) = nodes.first() else { continue };
            let main = nodes.iter().filter_map(|x| x.sum.main.as_ref()).min_by_key(|m| m.0);
            let comm = main.map_or_else(|| "?".into(), |m| clean(&m.1));
            let name = match first.kind {
                AppKind::Command => comm,
                AppKind::Container => format!("{comm} (podman {})", key.trim_start_matches("ctr:")),
                AppKind::Desktop => self.namer.desktop(&first.base_name).unwrap_or_else(|| short_id(&first.base_name)),
                _ => first.base_name.clone(),
            };
            let name = if name.trim().is_empty() { &key } else { &name };

            let c = self.cached.entry(key.as_str().into()).or_insert_with(|| Cached {
                seen: n,
                key: key.as_str().into(),
                name: Str::default(),
                units: Arc::default(),
            });
            c.seen = n;
            intern(&mut c.name, name);
            if !c.units.iter().map(|u| &u.cg).eq(nodes.iter().map(|x| &x.unit.cg)) {
                c.units = nodes.iter().map(|x| x.unit.clone()).collect();
            }

            let mut app = App {
                key: c.key.clone(),
                name: c.name.clone(),
                kind: first.kind,
                units: c.units.clone(),
                psi: [-1.0; 3],
                ..App::default()
            };
            let mut covered = 0;
            for x in &nodes {
                let s = &x.sum;
                app.n_procs += s.n;
                app.cpu += x.cpu_rate.unwrap_or(s.cpu);
                app.mem = app.mem.saturating_add(s.mem);
                app.swap = app.swap.saturating_add(x.swap);
                let (r, w) = x.io_rate.unwrap_or((s.io_r, s.io_w));
                app.io_r += r;
                app.io_w += w;
                covered += if x.io_rate.is_some() { s.n } else { s.io_ok };
                for (a, b) in app.psi.iter_mut().zip(x.psi) {
                    *a = a.max(b);
                }
                if let Some(q) = x.quota
                    && (app.quota.is_none() || x.throttled > app.throttled)
                {
                    app.quota = Some(q);
                }
                app.throttled = app.throttled.max(x.throttled);
                app.frozen |= x.frozen;
                if rank(x.guard) > rank(app.guard) {
                    app.guard = x.guard;
                }
            }
            app.cores = tightest(nodes.iter().map(|x| x.sum.cores), all_cores);
            app.io_cov = cov(covered, app.n_procs);
            for u in ucgs {
                key_of.insert(u, c.key.clone());
            }
            apps.push(app);
        }
        self.cached.retain(|_, c| c.seen == n);

        for (key, name, kind, s) in
            [(kernel_key, kernel_name, AppKind::Kernel, kernel), (other_key, other_name, AppKind::Other, other)]
        {
            if s.n == 0 {
                continue;
            }
            apps.push(App {
                key,
                name,
                kind,
                n_procs: s.n,
                cpu: s.cpu,
                mem: s.mem,
                io_r: s.io_r,
                io_w: s.io_w,
                io_cov: cov(s.io_ok, s.n),
                psi: [-1.0; 3],
                // No unit, so there is nothing to control: do not leave it Free.
                guard: Guard::NoPerm,
                ..App::default()
            });
        }
        apps.sort_by(|a, b| a.key.cmp(&b.key));

        for p in procs {
            if let Some(key) = key_of.get(&p.app) {
                p.app = key.clone();
            }
        }
        apps.into()
    }

    fn node(&self, id: AppId, unit: Unit) -> Node {
        let g = match &self.own_cg {
            Some(own) => guard(&id.key, &unit, own, self.uid),
            // Without knowing where mach is, no unit counts as free.
            None => match guard(&id.key, &unit, "", self.uid) {
                Guard::Free => Guard::Own,
                g => g,
            },
        };
        Node {
            seen: 0,
            base_key: id.key.into(),
            base_name: id.name,
            kind: id.kind,
            by_command: id.by_command,
            helper: ["libpod-conmon-", "libpod-healthcheck-"].iter().any(|p| unit.name.starts_with(p)),
            counts_own: !(unit.name.ends_with(".slice") || unit.name.starts_with("user@")),
            guard: g,
            path: self.cg_root.join(unit.cg.trim_start_matches('/')).join("x"),
            unit,
            fresh: true,
            read_at: 0.0,
            phase: self.nodes.len() as u64,
            n_procs: 0,
            cpu_prev: None,
            io_prev: None,
            sum: Sum::default(),
            cpu_rate: None,
            io_rate: None,
            throttled: 0.0,
            swap: 0,
            quota: None,
            frozen: false,
            psi: [-1.0; 3],
        }
    }
}

/// The app's limit level from the CPU count of each unit (0: unknown). One limited unit must show, like `quota`,
/// or nobody knows to remove it. Within a unit it is the reverse, take the widest process: many apps pin a few
/// processes themselves.
fn tightest(units: impl Iterator<Item = u16>, all: u16) -> Option<u16> {
    units.filter(|c| *c > 0).min().filter(|c| *c < all)
}

/// The stricter level wins when an app has several units.
fn rank(g: Guard) -> u8 {
    match g {
        Guard::Free => 0,
        Guard::NoPerm => 1,
        Guard::Session => 2,
        Guard::Own => 3,
    }
}

fn cov(covered: u32, total: u32) -> Cov {
    match covered {
        0 => Cov::None,
        c if c >= total => Cov::Full,
        _ => Cov::Partial,
    }
}

/// An id like `org.chromium.Chromium` without a .desktop file: take the last part.
fn short_id(id: &str) -> String {
    match id.rsplit_once('.') {
        Some((head, last)) if head.contains('.') && !last.is_empty() => last.into(),
        _ => id.into(),
    }
}

/// comm is set by the process itself: drop control characters, "?" if empty.
fn clean(comm: &str) -> String {
    let s: String = comm.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    match s.trim() {
        "" => "?".into(),
        t => t.into(),
    }
}

fn file<'a>(path: &mut PathBuf, name: &str, buf: &'a mut [u8]) -> Option<&'a str> {
    let full = buf.len();
    // ponytail: a full buffer means the file was cut off and the counters would be wrong, so treat it as unreadable.
    // 64 KiB holds about 600 devices in io.stat; if more is needed, let the buffer grow.
    let got = read_into(at(path, name), buf).ok().filter(|b| b.len() < full)?;
    std::str::from_utf8(got).ok()
}

/// cpu.stat and io.stat, medium tick.
fn read_counters(x: &mut Node, span: Option<f64>, ncpu: usize, skip: &HashSet<String>, buf: &mut [u8]) {
    (x.cpu_rate, x.io_rate, x.throttled) = (None, None, 0.0);
    if !x.counts_own {
        return;
    }
    let cpu = file(&mut x.path, "cpu.stat", buf).and_then(|s| {
        let get = |k: &str| s.lines().find_map(|l| l.strip_prefix(k)?.trim().parse::<u64>().ok());
        Some((get("usage_usec ")?, get("throttled_usec ").unwrap_or(0)))
    });
    let prev = std::mem::replace(&mut x.cpu_prev, cpu);
    // A counter going backwards means the unit was just recreated: drop the old baseline, sum by process this round.
    if let (Some(a), Some(b), Some(dt)) = (prev, cpu, span)
        && b.0 >= a.0
    {
        let cap = if ncpu == 0 { f64::INFINITY } else { ncpu as f64 * 100.0 };
        x.cpu_rate = Some(((b.0 - a.0) as f64 / dt / 1e4).min(cap) as f32);
        x.throttled = (b.1.saturating_sub(a.1) as f64 / dt / 1e4).min(100.0) as f32;
    }

    let io = file(&mut x.path, "io.stat", buf).map(|s| {
        let (mut r, mut w) = (0u64, 0u64);
        for line in s.lines() {
            let mut f = line.split_ascii_whitespace();
            if f.next().is_none_or(|dev| skip.contains(dev)) {
                continue;
            }
            for kv in f {
                let (slot, v) = match kv.split_once('=') {
                    Some(("rbytes", v)) => (&mut r, v),
                    Some(("wbytes", v)) => (&mut w, v),
                    _ => continue,
                };
                *slot = slot.saturating_add(v.parse().unwrap_or(0));
            }
        }
        (r, w)
    });
    let prev = std::mem::replace(&mut x.io_prev, io);
    if let (Some(a), Some(b), Some(dt)) = (prev, io, span) {
        x.io_rate = Some(((b.0.saturating_sub(a.0) as f64 / dt) as f32, (b.1.saturating_sub(a.1) as f64 / dt) as f32));
    }
}

/// swap, quota, freeze, PSI: slow tick.
fn read_slow(x: &mut Node, psi: &Pressure, buf: &mut [u8]) {
    x.quota = file(&mut x.path, "cpu.max", buf).and_then(|s| {
        let mut f = s.split_ascii_whitespace();
        let quota: u64 = f.next()?.parse().ok()?; // "max" means no limit
        let period: u64 = f.next()?.parse().ok().filter(|p| *p > 0)?;
        Some((quota as f64 / period as f64 * 100.0) as f32)
    });
    x.frozen = file(&mut x.path, "cgroup.events", buf).is_some_and(|s| s.lines().any(|l| l == "frozen 1"));
    if !x.counts_own {
        return;
    }
    x.swap = file(&mut x.path, "memory.swap.current", buf).and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let kinds = [("cpu.pressure", psi.cpu.some10), ("memory.pressure", psi.mem.some10), ("io.pressure", psi.io.some10)];
    for (out, (name, system)) in x.psi.iter_mut().zip(kinds) {
        // If nobody on the whole machine is waiting, skip reading thousands of files.
        // With slight stalling, ask only units that have someone running or waiting. With real stalling (the lowest
        // diagnose threshold is 5%), ask them all: that is when we need to know exactly who waits longest.
        *out = if system >= 5.0 || (system >= 1.0 && x.sum.busy) {
            file(&mut x.path, name, buf).map_or(-1.0, |s| parse_psi(s).0.avg10)
        } else {
            0.0
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collect::Collector;

    #[test]
    fn one_limited_unit_is_enough_to_show() {
        assert_eq!(tightest([32, 1, 4].into_iter(), 32), Some(1));
        assert_eq!(tightest([0, 32].into_iter(), 32), None, "an unreadable unit is not a limited one");
        assert_eq!(tightest([].into_iter(), 32), None);
        assert_eq!(tightest([8].into_iter(), 0), None, "without knowing how many the machine has, draw no conclusion");
    }

    const HEX: &str = "3f2a9c1b77d0aa11bb22cc33dd44ee55ff66778899aabbccddeeff0011223344";

    fn uid() -> u32 {
        // SAFETY: getuid cannot fail.
        unsafe { libc::getuid() }
    }

    fn hz() -> u64 {
        // SAFETY: sysconf takes no pointers.
        unsafe { libc::sysconf(libc::_SC_CLK_TCK) as u64 }
    }

    /// A path under user@ of the very uid running the test.
    fn user(rest: &str) -> String {
        let u = uid();
        format!("/user.slice/user-{u}.slice/user@{u}.service/{rest}")
    }

    /// A fake /proc and /sys/fs/cgroup tree, deleted even when an assert fails.
    struct Tree(PathBuf);
    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    impl Tree {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("mach-units-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(p.join("proc")).unwrap();
            Tree(p)
        }
        fn put(&self, rel: &str, data: &str) {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, data).unwrap();
        }
        /// State R: the unit is read every tick.
        fn stat(&self, pid: Pid, ppid: Pid, comm: &str, ticks: u64, start: u64) {
            self.stat_as('R', pid, ppid, comm, ticks, start);
        }
        fn stat_as(&self, state: char, pid: Pid, ppid: Pid, comm: &str, ticks: u64, start: u64) {
            let line = format!(
                "{pid} ({comm}) {state} {ppid} {pid} {pid} 0 -1 0 0 0 0 0 {ticks} 0 0 0 20 0 1 0 {start} 0 0 0 0 0 0 0 0 0 0 0 0 0 0 3\n"
            );
            self.put(&format!("proc/{pid}/stat"), &line);
        }
        /// RssAnon of each process: (500 − 100) pages.
        fn proc(&self, pid: Pid, comm: &str, start: u64, cg: &str) {
            self.stat(pid, 1, comm, 0, start);
            self.put(&format!("proc/{pid}/statm"), "900 500 100 1 0 300 0\n");
            self.put(&format!("proc/{pid}/cgroup"), &format!("0::{cg}\n"));
        }
        fn io(&self, pid: Pid, r: u64, w: u64) {
            self.put(&format!("proc/{pid}/io"), &format!("read_bytes: {r}\nwrite_bytes: {w}\n"));
        }
        fn cg(&self, cg: &str, file: &str, data: &str) {
            self.put(&format!("sys/fs/cgroup{cg}/{file}"), data);
        }
        fn usage(&self, cg: &str, usage: u64, throttled: u64) {
            self.cg(cg, "cpu.stat", &format!("usage_usec {usage}\nuser_usec 1\nthrottled_usec {throttled}\n"));
        }
        fn kill(&self, pid: Pid) {
            fs::remove_dir_all(self.0.join(format!("proc/{pid}"))).unwrap();
        }
        fn system_psi(&self, cpu: f32, mem: f32, io: f32) {
            for (f, v) in [("cpu", cpu), ("memory", mem), ("io", io)] {
                self.put(&format!("proc/pressure/{f}"), &format!("some avg10={v} avg60=0 avg300=0 total=1\n"));
            }
        }
    }

    /// Two consecutive snapshots, returns the one from the medium tick.
    fn medium(c: &mut Collector, mono: &mut f64) -> Snapshot {
        c.tick(*mono + 1.0, 0);
        *mono += 2.0;
        c.tick(*mono, 0)
    }

    fn app<'a>(s: &'a Snapshot, key: &str) -> &'a App {
        let keys: Vec<&str> = s.apps.iter().map(|a| &*a.key).collect();
        s.apps.iter().find(|a| &*a.key == key).unwrap_or_else(|| panic!("no {key} in {keys:?}"))
    }

    fn units(a: &App) -> Vec<&str> {
        a.units.iter().map(|u| &*u.name).collect()
    }

    fn consistent(s: &Snapshot) {
        for p in s.procs.iter() {
            assert_eq!(s.apps.iter().filter(|a| a.key == p.app).count(), 1, "pid {} app {}", p.key.pid, p.app);
        }
        assert_eq!(s.apps.iter().map(|a| a.n_procs as usize).sum::<usize>(), s.procs.len());
        assert!(s.apps.windows(2).all(|w| w[0].key < w[1].key), "sorted by key, no duplicates");
        assert!(s.apps.iter().all(|a| !a.name.trim().is_empty() && !a.key.is_empty()));
    }

    fn near(a: f32, b: f32) {
        assert!((a - b).abs() <= b.abs() * 1e-4 + 1e-3, "{a} differs from {b}");
    }

    #[test]
    fn grouping_keys_names_and_guard() {
        let t = Tree::new("group");
        let tmux = |n: &str| user(&format!("app.slice/tmux-spawn-{n}.scope"));
        let (a, b, z, mine) = (tmux("b"), tmux("a"), tmux("c"), tmux("mine"));
        t.proc(10, "zsh", 100, &a);
        t.proc(11, "cargo", 200, &a);
        t.proc(12, "rustc", 300, &a);
        t.proc(13, "zsh", 100, &b);
        t.proc(14, "cargo", 400, &b);
        t.proc(15, "zsh", 100, &z);
        t.proc(16, "bash", 100, &mine);
        t.proc(17, "a b:(c)", 200, &mine);
        t.put("proc/self/cgroup", &format!("0::{mine}\n"));

        // conmon starts before everything, the main scope has catatonit as init.
        let conmon = user(&format!("user.slice/libpod-conmon-{HEX}.scope"));
        let ctr = user(&format!("user.slice/libpod-{HEX}.scope/container"));
        t.proc(20, "conmon", 10, &conmon);
        t.proc(21, "pasta", 11, &conmon);
        t.proc(22, "catatonit", 12, &ctr);
        t.proc(23, "sh", 13, &ctr);
        t.proc(24, "postgres", 14, &ctr);
        // A healthcheck born before postgres in the pid table still must not name the app.
        t.proc(25, "podman", 1, &user(&format!("app.slice/libpod-healthcheck-{HEX}-225e5302da8d6c14.service")));

        let chrome = user("app.slice/app-com.google.Chrome-9076.scope");
        for pid in 30..33 {
            t.proc(pid, "chrome", 500, &chrome);
        }
        t.put("usr/share/applications/com.google.Chrome.desktop", "[Desktop Entry]\nName=Google Chrome\n");
        // The launcher runs Chrome in its own service with a different id, same display name.
        t.put("usr/share/applications/google-chrome.desktop", "[Desktop Entry]\nName=Google Chrome\n");
        t.proc(34, "cat", 500, &user("app.slice/app-google\\x2dchrome@b690.service"));
        t.proc(33, "kate", 500, &user("app.slice/app-org.kde.kate@1.service"));
        t.proc(40, "kwin", 500, &user("session.slice/plasma-kwin_wayland.service"));
        t.proc(41, "dbus", 500, "/system.slice/dbus-broker.service");
        t.proc(2, "kthreadd", 1, "/");
        t.stat(3, 2, "kworker/0", 0, 1);
        t.put("proc/3/cgroup", "0::/\n");
        t.proc(4, "stray", 1, "/");

        let mut c = Collector::new(&t.0);
        let s = c.tick(0.0, 0);
        consistent(&s);

        let cargo = app(&s, "cmd:cargo");
        assert_eq!((&*cargo.name, cargo.kind, cargo.n_procs), ("cargo", AppKind::Command, 5));
        assert_eq!(units(cargo), ["tmux-spawn-a.scope", "tmux-spawn-b.scope"]);
        assert_eq!(cargo.mem, 5 * 400 * 4096);
        assert_eq!(app(&s, "cmd:zsh").n_procs, 1);
        let own = app(&s, "cmd:a b:(c)");
        assert_eq!((own.guard, &*own.name), (Guard::Own, "a b:(c)"));

        let pg = app(&s, "ctr:3f2a9c1b77d0");
        assert_eq!((&*pg.name, pg.n_procs), ("postgres (podman 3f2a9c1b77d0)", 6));
        assert_eq!(pg.units.len(), 3);
        assert_eq!(pg.guard, Guard::Free);

        let ch = app(&s, "app:com.google.Chrome");
        assert_eq!((&*ch.name, ch.n_procs, ch.guard, ch.units.len()), ("Google Chrome", 4, Guard::Free, 2));
        assert_eq!(&*app(&s, "app:org.kde.kate").name, "kate");
        assert_eq!(app(&s, "svc:plasma-kwin_wayland").guard, Guard::Session);
        assert_eq!(app(&s, "sys:dbus-broker").guard, Guard::NoPerm);
        let k = app(&s, "kernel");
        assert_eq!((k.n_procs, k.guard, k.units.len(), k.psi), (2, Guard::NoPerm, 0, [-1.0; 3]));
        assert_eq!(app(&s, "other").n_procs, 1);

        // Next tick with unchanged content: strings and unit arrays are reused, order is kept.
        let mut mono = 0.0;
        let s2 = medium(&mut c, &mut mono);
        consistent(&s2);
        for (x, y) in s.apps.iter().zip(s2.apps.iter()) {
            assert!(Arc::ptr_eq(&x.key, &y.key) && Arc::ptr_eq(&x.name, &y.name), "{}", x.key);
            assert!(Arc::ptr_eq(&x.units, &y.units), "{}", x.key);
        }

        // zsh spawns a command: the key of the scope changes. A unit with no processes left disappears and the cache is
        // cleaned.
        t.proc(18, "make", 900, &z);
        t.kill(33);
        let s3 = medium(&mut c, &mut mono);
        consistent(&s3);
        assert_eq!(app(&s3, "cmd:make").n_procs, 2);
        assert!(s3.apps.iter().all(|a| &*a.key != "cmd:zsh" && &*a.key != "app:org.kde.kate"));
        assert_eq!((c.units.nodes.len(), c.units.cached.len()), (11, 7));
        assert!(!c.units.paths.keys().any(|p| p.contains("kate")));
    }

    #[test]
    fn unreadable_own_cgroup_leaves_nothing_free() {
        let t = Tree::new("own");
        t.proc(5, "chrome", 1, &user("app.slice/app-com.google.Chrome-1.scope"));
        t.proc(6, "kwin", 1, &user("session.slice/plasma-kwin_wayland.service"));
        t.proc(7, "sshd", 1, "/system.slice/sshd.service");
        t.proc(2, "kthreadd", 1, "/");
        let s = Collector::new(&t.0).tick(0.0, 0);
        assert!(s.apps.iter().all(|a| a.guard != Guard::Free));
        assert_eq!(app(&s, "app:com.google.Chrome").guard, Guard::Own);
        assert_eq!(app(&s, "svc:plasma-kwin_wayland").guard, Guard::Session);
    }

    #[test]
    fn cpu_from_cgroup_and_fallbacks() {
        let t = Tree::new("cpu");
        let hz = hz();
        let svc = |n: &str| format!("/system.slice/{n}.service");
        let (parent, nostat, back) = (svc("parent"), svc("nostat"), svc("back"));
        let child = format!("{parent}/child");
        let start = 0;
        t.proc(10, "p", start, &parent);
        t.proc(11, "c", start, &child);
        t.proc(12, "n", start, &nostat);
        t.proc(13, "b", start, &back);
        // A process directly inside a slice: the slice's cpu.stat includes other units, so it is not used.
        t.proc(14, "loose", start, "/system.slice");
        t.usage(&parent, 1_000_000, 0);
        t.usage(&child, 900_000, 0);
        t.usage(&back, 50_000_000, 0);
        t.usage("/system.slice", 0, 0);
        let mut c = Collector::new(&t.0);
        let s = c.tick(0.0, 0);
        assert!(s.apps.iter().all(|a| a.cpu == 0.0));

        // 1 core-second in 2 seconds is 50% for every process.
        for (pid, comm) in [(10, "p"), (11, "c"), (12, "n"), (13, "b"), (14, "loose")] {
            t.stat(pid, 1, comm, hz, start);
        }
        t.usage(&parent, 4_000_000, 500_000); // 3 s of CPU in 2 s
        t.usage(&child, 2_900_000, 0);
        t.usage(&back, 10, 0); // recreated under the same name between two ticks
        t.usage("/system.slice", 90_000_000, 0);
        let new = svc("new");
        t.proc(15, "w", 2 * hz, &new);
        t.stat(15, 1, "w", hz / 2, 2 * hz);
        t.usage(&new, 77_000_000, 0);
        let mut mono = 0.0;
        let s = medium(&mut c, &mut mono);
        consistent(&s);
        let p = app(&s, "sys:parent");
        near(p.cpu, 150.0); // parent only, the child is not added again
        near(p.throttled, 25.0);
        near(app(&s, "sys:nostat").cpu, 50.0);
        near(app(&s, "sys:back").cpu, 50.0);
        near(app(&s, "unit:system.slice").cpu, 50.0);
        near(app(&s, "sys:new").cpu, 25.0); // new unit: no baseline yet

        // A unit vanishes for one tick and comes back with a smaller number.
        t.kill(10);
        t.kill(11);
        let s = medium(&mut c, &mut mono);
        assert!(s.apps.iter().all(|a| &*a.key != "sys:parent"));
        t.proc(16, "p", 0, &parent);
        t.usage(&parent, 100, 0);
        let s = medium(&mut c, &mut mono);
        assert_eq!(app(&s, "sys:parent").cpu, 0.0);
        t.usage(&parent, 1_000_100, 0);
        let s = medium(&mut c, &mut mono);
        near(app(&s, "sys:parent").cpu, 50.0);

        // Gap: everything is 0, then computed from the new baseline.
        t.usage(&parent, 900_000_000, 0);
        mono += 100.0;
        let s = c.tick(mono, 0);
        assert!(s.gap && s.apps.iter().all(|a| a.cpu == 0.0 && a.throttled == 0.0));
        t.usage(&parent, 901_000_000, 0);
        // After a gap n may be odd: tick until apps changes.
        let mut next = c.tick(mono + 1.0, 0);
        mono += 1.0;
        if Arc::ptr_eq(&next.apps, &s.apps) {
            mono += 1.0;
            next = c.tick(mono, 0);
            near(app(&next, "sys:parent").cpu, 50.0);
        } else {
            near(app(&next, "sys:parent").cpu, 100.0);
        }
    }

    #[test]
    fn idle_unit_is_read_less_often() {
        let t = Tree::new("idle");
        let svc = "/system.slice/idle.service";
        t.proc(5, "idle", 0, svc);
        t.stat_as('S', 5, 1, "idle", 0, 0);
        t.usage(svc, 0, 0);
        let mut c = Collector::new(&t.0);
        let mut mono = 0.0;
        c.tick(mono, 0);
        // Idle, but cpu.stat grows by 3 CPU-seconds (short-lived processes). The next read is 6 seconds from the
        // baseline, so it must give 50%, not 150% as when dividing by one 2-second tick.
        t.usage(svc, 3_000_000, 0);
        let seen: Vec<f32> = (0..8).map(|_| app(&medium(&mut c, &mut mono), "sys:idle").cpu).collect();
        assert_eq!(seen.iter().filter(|c| **c > 0.0).count(), 1, "{seen:?}");
        near(seen.iter().copied().fold(0.0, f32::max), 50.0);
        // While busy it is read every tick.
        let mut usage = 3_000_000;
        for i in 0..8 {
            usage += 1_000_000;
            t.usage(svc, usage, 0);
            let cpu = app(&medium(&mut c, &mut mono), "sys:idle").cpu;
            if i >= 4 {
                near(cpu, 50.0);
            }
        }
    }

    #[test]
    fn io_stat_skips_virtual_devices_and_falls_back_to_procs() {
        let t = Tree::new("io");
        for (name, dev) in [("nvme0n1", "259:0"), ("dm-0", "252:0"), ("zram0", "253:0")] {
            t.put(&format!("sys/block/{name}/dev"), &format!("{dev}\n"));
        }
        let (sys, usr) = ("/system.slice/a.service", user("app.slice/b.service"));
        t.proc(5, "a", 0, sys);
        t.proc(6, "b1", 0, &usr);
        t.proc(7, "b2", 0, &usr);
        t.io(6, 0, 0); // pid 7 has unreadable io
        let stat =
            |r: u64| format!("259:0 rbytes={r} wbytes={} rios=1\n252:0 rbytes={r} wbytes=9\n253:0 rbytes={r}\n", 2 * r);
        t.cg(sys, "io.stat", &stat(1000));
        let mut c = Collector::new(&t.0);
        c.tick(0.0, 0);
        t.cg(sys, "io.stat", &stat(5000));
        t.io(6, 8192, 4096);
        let mut mono = 0.0;
        let s = medium(&mut c, &mut mono);
        let a = app(&s, "sys:a");
        near(a.io_r, 2000.0); // only 259:0
        near(a.io_w, 4000.0);
        assert_eq!(a.io_cov, Cov::Full);
        let b = app(&s, "svc:b");
        near(b.io_r, 4096.0);
        near(b.io_w, 2048.0);
        assert_eq!(b.io_cov, Cov::Partial);
        fs::remove_file(t.0.join("proc/6/io")).unwrap();
        let s = medium(&mut c, &mut mono);
        assert_eq!(app(&s, "svc:b").io_cov, Cov::None);
    }

    #[test]
    fn long_io_stat_is_whole_or_nothing() {
        let t = Tree::new("io-long");
        for i in 0..2000 {
            t.put(&format!("sys/block/loop{i}/dev"), &format!("7:{i}\n"));
        }
        t.put("sys/block/md0/dev", "9:0\n");
        let a = "/system.slice/a.service";
        t.proc(5, "a", 0, a);
        // The real disk comes after `n` virtual devices; software RAID counts exactly those bytes again.
        let stat = |n: u32, r: u64| {
            let loops: String = (0..n).map(|i| format!("7:{i} rbytes=123456789 wbytes=0 rios=1 wios=0\n")).collect();
            format!("{loops}9:0 rbytes={r} wbytes=0\n259:0 rbytes={r} wbytes=0\n")
        };
        let rate = |n: u32| {
            t.cg(a, "io.stat", &stat(n, 1000));
            let mut c = Collector::new(&t.0);
            c.tick(0.0, 0);
            t.cg(a, "io.stat", &stat(n, 5000));
            let s = medium(&mut c, &mut 0.0);
            let a = app(&s, "sys:a");
            (a.io_r, a.io_cov)
        };
        assert_eq!(rate(80), (2000.0, Cov::Full));
        // Longer than the whole buffer: say unknown, never make a number up.
        let (r, cov) = rate(2000);
        assert_eq!(r, 0.0);
        assert_ne!(cov, Cov::Full);
    }

    #[test]
    fn slow_numbers_quota_frozen_swap_and_psi() {
        let t = Tree::new("slow");
        let tmux = |n: &str| user(&format!("app.slice/tmux-spawn-{n}.scope"));
        let (a, b) = (tmux("a"), tmux("b"));
        t.proc(5, "make", 1, &a);
        t.proc(6, "make", 1, &b);
        for (cg, max, frozen, swap, psi) in [(&a, "max 100000", 0, 100, 3.5), (&b, "50000 100000", 1, 23, 7.25)] {
            t.cg(cg, "cpu.max", &format!("{max}\n"));
            t.cg(cg, "cgroup.events", &format!("populated 1\nfrozen {frozen}\n"));
            t.cg(cg, "memory.swap.current", &format!("{swap}\n"));
            for f in ["cpu", "memory"] {
                t.cg(cg, &format!("{f}.pressure"), &format!("some avg10={psi} avg60=0 avg300=0 total=1\n"));
            }
        }
        // cpu above the threshold, memory below it, io above it but the unit has no file.
        t.system_psi(1.0, 0.99, 30.0);
        let mut c = Collector::new(&t.0);
        let s = c.tick(0.0, 0);
        let m = app(&s, "cmd:make");
        assert_eq!((m.swap, m.frozen, m.quota), (123, true, Some(50.0)));
        assert_eq!(m.psi, [7.25, 0.0, -1.0]);

        // An odd slow tick (n = 5) only reads into the cache: apps changes on the next medium tick.
        for cg in [&a, &b] {
            t.cg(cg, "cgroup.events", "frozen 0\n");
            t.cg(cg, "cpu.max", "max 100000\n");
        }
        t.system_psi(0.0, 5.0, 0.0);
        let mut last = s;
        for i in 1..5 {
            last = c.tick(f64::from(i), 0);
        }
        assert!(app(&last, "cmd:make").frozen, "keeps the old value until the slow tick");
        let five = c.tick(5.0, 0);
        assert!(Arc::ptr_eq(&five.apps, &last.apps) && Arc::ptr_eq(&five.procs, &last.procs));
        let six = c.tick(6.0, 0);
        let m = app(&six, "cmd:make");
        assert_eq!((m.frozen, m.quota, m.psi), (false, None, [0.0, 7.25, 0.0]));
    }

    /// Real machine, read only: cargo test --release machine_apps -- --ignored --nocapture
    #[test]
    #[ignore]
    fn machine_apps() {
        let mut c = Collector::new(Path::new("/"));
        let now = || {
            let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
            // SAFETY: pointer to a valid local variable.
            unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut t) };
            t.tv_sec as f64 + t.tv_nsec as f64 / 1e9
        };
        let ncpu = std::thread::available_parallelism().map_or(1, |n| n.get()) as f32;
        let mut s = c.tick(now(), 0);
        let (mut apps, mut machine, mut pair) = (0.0, 0.0, 0.0);
        for i in 1..=40 {
            std::thread::sleep(std::time::Duration::from_secs(1));
            s = c.tick(now(), 0);
            pair += s.sys.cpu.total * ncpu / 2.0;
            // Medium tick (even i): the app numbers cover the last 2 seconds. The first 10 seconds are warm-up.
            if i % 2 == 0 {
                if i > 10 {
                    let sum: f32 = s.apps.iter().map(|a| a.cpu).sum();
                    println!("Σ app {sum:.0}% machine {pair:.0}%");
                    apps += sum;
                    machine += pair;
                }
                pair = 0.0;
            }
        }
        println!("Σ app / machine = {:.3}", apps / machine);
        consistent(&s);
        let with_units: usize = s.apps.iter().map(|a| a.units.len()).sum();
        println!("apps {}, units with processes {with_units}, processes {}", s.apps.len(), s.procs.len());
        for kind in [
            AppKind::Container,
            AppKind::Service,
            AppKind::System,
            AppKind::Desktop,
            AppKind::Command,
            AppKind::Session,
            AppKind::Other,
        ] {
            println!("  {kind:?} {}", s.apps.iter().filter(|a| a.kind == kind).count());
        }
        let mut top: Vec<&App> = s.apps.iter().collect();
        top.sort_by(|a, b| (b.cpu, b.mem).partial_cmp(&(a.cpu, a.mem)).unwrap_or(std::cmp::Ordering::Equal));
        for a in top.iter().take(25) {
            println!(
                "{:<42} {:<34} u={} p={} cpu={:.1} mem={}MiB {:?}",
                a.key,
                a.name,
                a.units.len(),
                a.n_procs,
                a.cpu,
                a.mem >> 20,
                a.guard
            );
        }
        for a in s.apps.iter().filter(|a| {
            ["app:", "cmd:", "session"].iter().any(|p| a.key.starts_with(p))
                || ["kwin", "plasmashell", "dbus", "fcitx"].iter().any(|p| a.key.contains(p))
                || a.guard == Guard::Own
        }) {
            println!("* {:<42} {:<34} u={} {:?}", a.key, a.name, a.units.len(), a.guard);
        }
        let own = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        let me = std::process::id() as Pid;
        let mine = s.procs.iter().find(|p| p.key.pid == me).expect("sees itself");
        assert_eq!(app(&s, &mine.app).guard, Guard::Own, "{own}");
    }
}
