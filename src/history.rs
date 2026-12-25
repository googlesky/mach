//! History ring buffer. Contract: docs/PLAN.md sections 3.2, 3.3.

use crate::model::{App, Cause, Cov, Detail, Level, NetKind, Proc, ProcKey, Rest, Snapshot, Str};
use std::collections::{BTreeMap, HashMap, VecDeque, vec_deque};
use std::sync::Arc;

pub const CAP: usize = 3600; // number of snapshots, about 1 hour
pub const PROC_K: usize = 48;
pub const CPU_K: usize = 12; // the trimmed copy always keeps about this many of the top CPU apps
pub const LEAK_EVERY: u64 = 10; // one RAM leak sample every 10 snapshots
pub const LEAK_CAP: usize = 360; // samples kept per app
const LEAK_MIN: usize = 30; // needs 5 full minutes before it is considered
const LEAK_WINDOW: usize = 180; // regression over at most 30 minutes
const LEAK_ABSENT: u64 = 6; // absent for this many samples in a row drops the series
const ETA_SPAN: usize = 600; // number of snapshots used to guess when RAM and swap run out
const EVENT_HOLD: usize = 3; // number of snapshots in a row a cause must hold to become an event
const CALM_HOLD: usize = 60; // after a note, this many calm snapshots before it counts as over
const DIFF_APPS: usize = 40; // maximum number of app rows in `diff`

pub struct History {
    ring: VecDeque<Snapshot>, // top-K trimmed snapshots, oldest first, seq increasing
    live: Option<Snapshot>,
    leak: HashMap<Str, Series>,
    times: VecDeque<f64>, // times of the samples, by `clock`; each app's series lines up with its tail
    clock: f64,           // seconds, the running sum of `dt`
    since: u64,           // number of snapshots since the last sample
    samples: u64,         // sequence number of the newest sample
    found: Option<Leak>,
}

struct Series {
    name: Str,
    points: VecDeque<(f32, u32)>, // (mem + swap, number of processes)
    seen: u64,                    // last sample in which the app was present
}

impl Default for History {
    fn default() -> Self {
        Self::new()
    }
}

impl History {
    pub fn new() -> Self {
        // Allocate everything once: letting VecDeque double itself leaves a few MB over budget.
        Self {
            ring: VecDeque::with_capacity(CAP),
            live: None,
            leak: HashMap::new(),
            times: VecDeque::new(),
            clock: 0.0,
            since: 0,
            samples: 0,
            found: None,
        }
    }

    pub fn push(&mut self, s: Snapshot) {
        // A tick without a process scan sends the same old Arc again: reuse the trimmed snapshot, no computing or
        // allocating.
        let reused = match (&self.live, self.ring.back()) {
            (Some(p), Some(c)) if Arc::ptr_eq(&p.procs, &s.procs) && Arc::ptr_eq(&p.apps, &s.apps) => {
                Some((c.procs.clone(), c.apps.clone(), c.rest.clone()))
            }
            _ => None,
        };
        let old = match reused {
            Some((procs, apps, rest)) => with_lists(&s, procs, apps, rest),
            None => top_k(&s),
        };
        if self.ring.len() >= CAP {
            self.ring.pop_front();
        }
        self.ring.push_back(old);
        if s.gap {
            // Sleeping breaks the time scale: start over.
            self.leak.clear();
            self.times.clear();
            self.found = None;
            self.since = 0;
        } else {
            self.clock += seconds(s.dt);
            self.since += 1;
            if self.since >= LEAK_EVERY {
                self.sample(&s);
            }
        }
        self.live = Some(s);
    }

    /// Takes a sample of every app in the live snapshot, then recomputes the leak result.
    fn sample(&mut self, s: &Snapshot) {
        self.since = 0;
        self.samples += 1;
        let now = self.samples;
        if self.times.len() >= LEAK_CAP {
            self.times.pop_front();
        }
        self.times.push_back(self.clock);
        for a in s.apps.iter() {
            let series = self.leak.entry(a.key.clone()).or_insert_with(|| Series {
                name: a.name.clone(),
                points: VecDeque::with_capacity(LEAK_CAP),
                seen: 0,
            });
            if series.seen != now {
                series.seen = now;
                series.name = a.name.clone();
                series.push((a.mem.saturating_add(a.swap) as f32, a.n_procs));
            }
        }
        self.leak.retain(|_, series| {
            let missed = now - series.seen;
            // After a short absence keep the old value so the series does not drift off the time axis.
            if (1..LEAK_ABSENT).contains(&missed)
                && let Some(&last) = series.points.back()
            {
                series.push(last);
            }
            missed < LEAK_ABSENT
        });
        self.found = self.find_leak();
    }

    /// The present app that is growing steadily with the steepest slope (section 6 of the plan).
    fn find_leak(&self) -> Option<Leak> {
        let mut best: Option<Leak> = None;
        let mut ys = Vec::with_capacity(LEAK_WINDOW);
        for (key, series) in &self.leak {
            let n = series.points.len().min(LEAK_WINDOW);
            if series.seen != self.samples || n < LEAK_MIN {
                continue;
            }
            let start = series.points.len() - n;
            let (Some(&t0), Some(&t1)) = (self.times.get(self.times.len().saturating_sub(n)), self.times.back()) else {
                continue;
            };
            let span = (t1 - t0) as f32;
            ys.clear();
            ys.extend(series.points.range(start..).map(|p| p.0));
            let (rate, r2) = linreg(&ys, span / (n - 1) as f32);
            let (Some(&(y0, p0)), Some(&(y1, p1))) = (series.points.get(start), series.points.back()) else {
                continue;
            };
            let grown = rate * span; // along the regression line, so noise at the two ends does not decide
            if rate <= 0.0 || r2 < 0.9 || grown < (0.1 * y0).max((64u64 << 20) as f32) || !mostly_rising(&ys) {
                continue;
            }
            // With more processes (say, more tabs) the RAM per process must also grow 10% to count.
            // ponytail: compares the two ends of the window; a new process much bigger than the average still gets
            // through. To be stricter, track each process.
            if p1 > p0 && y1 / (p1 as f32) < 1.1 * y0 / (p0.max(1) as f32) {
                continue;
            }
            if best.as_ref().is_none_or(|b| rate > b.rate) {
                let (app, name) = (key.clone(), series.name.clone());
                best = Some(Leak { app, name, rate, window_s: span, eta_s: None });
            }
        }
        if let Some(leak) = &mut best {
            leak.eta_s = self.eta();
        }
        best
    }

    /// Seconds until free RAM plus free swap reaches 0, if it is falling steadily and that is less than 24 hours away.
    fn eta(&self) -> Option<f32> {
        let recent = self.ring.iter().rev().take(ETA_SPAN).take_while(|s| !s.gap);
        let mut ys = Vec::with_capacity(ETA_SPAN);
        let (mut span, mut newer_dt) = (0.0, 0.0);
        for s in recent {
            let m = &s.sys.mem;
            ys.push(m.avail.saturating_add(m.swap_total.saturating_sub(m.swap_used)) as f32);
            span += newer_dt;
            newer_dt = seconds(s.dt);
        }
        ys.reverse();
        let (slope, r2) = linreg(&ys, (span / ys.len().saturating_sub(1) as f64) as f32);
        let eta = *ys.last()? / -slope;
        (slope < 0.0 && r2 >= 0.8 && eta <= 86_400.0).then_some(eta)
    }

    pub fn live(&self) -> Option<&Snapshot> {
        self.live.as_ref()
    }

    pub fn len(&self) -> usize {
        self.ring.len()
    }

    /// `back = 0` is the newest history snapshot.
    pub fn get(&self, back: usize) -> Option<&Snapshot> {
        self.ring.get(self.ring.len().checked_sub(1)?.checked_sub(back)?)
    }

    pub fn at_seq(&self, seq: u64) -> Option<&Snapshot> {
        // seq goes up by 1 per snapshot, so subtracting gives the index; a hole throws it off, then use binary search.
        let i = seq.checked_sub(self.ring.front()?.seq)?;
        match usize::try_from(i).ok().and_then(|i| self.ring.get(i)) {
            Some(s) if s.seq == seq => Some(s),
            _ => self.ring.get(self.ring.binary_search_by_key(&seq, |s| s.seq).ok()?),
        }
    }

    /// Heatmap matrix, row 0 is the newest. `out` = number of rows × ncpu cells; returns ncpu (core count of the newest
    /// snapshot).
    ///
    /// Groups are anchored to the absolute seq: group `g` holds the seqs in `[g*per_row, (g+1)*per_row)`, so
    /// adding snapshots does not change old rows. `back0` is counted in snapshots; row 0 is the WHOLE group containing
    /// `get(back0)`, row `r` is group `get(back0).seq / per_row - r` (when seq is contiguous).
    ///
    /// A cell = max busy in the group, 0..=254; a group with a `gap` snapshot is 255. Only rows with data are
    /// written: number of rows = `out.len() / ncpu`, which can be less than `rows`, the UI draws the missing part.
    pub fn core_rows(&self, back0: usize, rows: usize, per_row: usize, out: &mut Vec<u8>) -> usize {
        out.clear();
        let ncpu = self.ring.back().map_or(0, |s| s.sys.cpu.cores.len());
        self.groups(back0, rows, per_row, |group| {
            let row = out.len();
            out.resize(row + ncpu, 0);
            for s in group {
                for c in 0..ncpu {
                    let v = if s.gap {
                        255
                    } else {
                        // NaN cast to u8 becomes 0.
                        s.sys.cpu.cores.get(c).map_or(0, |core| (core.busy.clamp(0.0, 100.0) * 2.54).round() as u8)
                    };
                    if let Some(cell) = out.get_mut(row + c) {
                        *cell = (*cell).max(v);
                    }
                }
            }
        });
        ncpu
    }

    /// One value per row (the max of the group, non-finite values skipped), rows split exactly as in `core_rows`.
    pub fn series(&self, f: impl Fn(&Snapshot) -> f32, back0: usize, rows: usize, per_row: usize, out: &mut Vec<f32>) {
        out.clear();
        self.groups(back0, rows, per_row, |group| {
            out.push(group.map(&f).filter(|v| v.is_finite()).reduce(f32::max).unwrap_or(0.0));
        });
    }

    /// Calls `row` for each seq group, newest first.
    fn groups(&self, back0: usize, rows: usize, per_row: usize, mut row: impl FnMut(vec_deque::Iter<'_, Snapshot>)) {
        let per = per_row.max(1) as u64;
        let Some(first) = self.get(back0) else { return };
        let g0 = first.seq / per;
        let mut end = self.ring.partition_point(|s| s.seq / per <= g0);
        for _ in 0..rows {
            let Some(last) = end.checked_sub(1).and_then(|i| self.ring.get(i)) else { break };
            let g = last.seq / per;
            let start = self.ring.partition_point(|s| s.seq / per < g);
            row(self.ring.range(start..end));
            end = start;
        }
    }

    /// Cause changes, oldest first: (first seq of the run, level at that point, cause). Runs shorter than
    /// `EVENT_HOLD` and Warmup are skipped, so flickering makes no events. The oldest stretch in the ring
    /// is not an event (there is nothing before it to compare with, and its seq slides every tick once the ring is
    /// full), unless it comes right after Warmup and is already not Fine. After a note (level Note) it takes
    /// `CALM_HOLD` calm snapshots to count as over: a laptop hitting the thermal limit and leaving it every 15 seconds
    /// is one spell, not hundreds of marks.
    // ponytail: scans the whole ring on every call (a few tens of µs), cache by newest seq if it becomes a hot spot.
    pub fn events(&self) -> Vec<(u64, Level, Cause)> {
        let mut out = Vec::new();
        // (cause, whether it reached Warn or higher) of the spell in progress.
        let mut accepted: Option<(Cause, bool)> = None;
        let (mut now, mut first, mut level, mut held) = ((Cause::Warmup, false), 0, Level::Ok, 0);
        for s in &self.ring {
            let c = (s.verdict.cause, matches!(s.verdict.level, Level::Warn | Level::Crit));
            if c.0 == Cause::Warmup {
                accepted.get_or_insert((Cause::Fine, false));
                held = 0;
                continue;
            }
            if held == 0 || c != now {
                (now, first, level, held) = (c, s.seq, s.verdict.level, 0);
            }
            held += 1;
            let calm = now.0 == Cause::Fine && accepted.is_some_and(|a| a.0 != Cause::Fine && !a.1);
            if held != if calm { CALM_HOLD } else { EVENT_HOLD } {
                continue;
            }
            // With the same cause, only getting worse is news.
            if accepted.is_none_or(|a| a.0 != now.0 || (now.1 && !a.1)) {
                if accepted.is_some() {
                    out.push((first, level, now.0));
                }
                accepted = Some(now);
            }
        }
        out
    }

    /// Result from the newest RAM leak sample.
    pub fn leak(&self) -> Option<&Leak> {
        self.found.as_ref()
    }
}

impl Series {
    fn push(&mut self, point: (f32, u32)) {
        if self.points.len() >= LEAK_CAP {
            self.points.pop_front();
        }
        self.points.push_back(point);
    }
}

/// Turns `dt` into usable seconds: drops negative and non-finite values.
fn seconds(dt: f32) -> f64 {
    if dt.is_finite() { f64::from(dt.max(0.0)) } else { 0.0 }
}

/// At least 80% of consecutive steps do not go down. Judged on the averages of about ten blocks (aligned to the tail),
/// not on single samples: with RAM noise of a few percent, nearly half of the raw steps go down.
fn mostly_rising(ys: &[f32]) -> bool {
    let k = (ys.len() / 10).max(1);
    let (mut steps, mut up, mut newer) = (0, 0, None);
    for block in ys.rchunks_exact(k) {
        let mean = block.iter().sum::<f32>() / k as f32;
        if let Some(newer) = newer {
            steps += 1;
            up += u32::from(newer >= mean);
        }
        newer = Some(mean);
    }
    up * 5 >= steps * 4
}

/// Marks the `k` highest scoring items; on a tie the earlier item wins.
fn pick<T>(items: &[T], keep: &mut [bool], k: usize, score: impl Fn(&T) -> f64) {
    // Scores of 0 and NaN take no slot: on an idle machine, processes doing nothing are not stored.
    let mut ranked: Vec<(f64, usize)> =
        items.iter().enumerate().map(|(i, x)| (score(x), i)).filter(|r| r.0 > 0.0).collect();
    if ranked.len() > k {
        ranked.select_nth_unstable_by(k, |a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        ranked.truncate(k);
    }
    for (_, i) in ranked {
        if let Some(slot) = keep.get_mut(i) {
            *slot = true;
        }
    }
}

fn with_lists(s: &Snapshot, procs: Arc<[Proc]>, apps: Arc<[App]>, rest: Rest) -> Snapshot {
    Snapshot {
        seq: s.seq,
        wall: s.wall,
        dt: s.dt,
        gap: s.gap,
        sys: s.sys.clone(),
        procs,
        apps,
        rest,
        verdict: s.verdict.clone(),
    }
}

/// The history copy of `s`: the heaviest processes and apps, in their original order; what is cut is added to `rest`.
pub fn top_k(s: &Snapshot) -> Snapshot {
    let mut keep = vec![false; s.procs.len()];
    pick(&s.procs, &mut keep, 16, |p| p.cpu.into());
    pick(&s.procs, &mut keep, 16, |p| p.mem as f64);
    pick(&s.procs, &mut keep, 8, |p| f64::from(p.io_r) + f64::from(p.io_w));
    pick(&s.procs, &mut keep, 8, |p| f64::from(p.net_rx) + f64::from(p.net_tx));
    let mut rest = s.rest.clone();
    let mut procs = Vec::with_capacity(PROC_K.min(s.procs.len()));
    for (p, kept) in s.procs.iter().zip(keep) {
        if kept {
            procs.push(p.clone());
        } else {
            rest.procs += 1;
            rest.cpu += if p.cpu.is_finite() { p.cpu } else { 0.0 };
            rest.mem = rest.mem.saturating_add(p.mem);
        }
    }

    let mut keep = vec![false; s.apps.len()];
    pick(&s.apps, &mut keep, CPU_K, |a| a.cpu.into());
    pick(&s.apps, &mut keep, 12, |a| a.mem as f64);
    pick(&s.apps, &mut keep, 4, |a| f64::from(a.io_r) + f64::from(a.io_w));
    pick(&s.apps, &mut keep, 4, |a| f64::from(a.net_rx) + f64::from(a.net_tx));
    let apps: Vec<App> = s.apps.iter().zip(keep).filter(|(_, kept)| *kept).map(|(a, _)| a.clone()).collect();
    rest.apps += (s.apps.len() - apps.len()) as u32;

    with_lists(s, procs.into(), apps.into(), rest)
}

/// State shared between the collector thread and the UI, always inside an `Arc<Mutex<_>>`.
#[derive(Default)]
pub struct Shared {
    pub hist: History,
    pub watch: Option<ProcKey>,
    pub detail: Option<Detail>,
}

pub struct Leak {
    pub app: Str,
    pub name: Str,
    pub rate: f32, // bytes/second
    pub window_s: f32,
    pub eta_s: Option<f32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Metric {
    Cpu,
    Mem,
    Swap,
    Io,
    Net,
    Gpu,
}

/// `key == None`: a whole-machine row, `name` is empty, the interface labels it by `metric`.
#[derive(Clone, Debug)]
pub struct DiffRow {
    pub key: Option<Str>,
    pub name: Str,
    pub metric: Metric,
    pub a: Option<f32>, // None: that side has no number (app outside the top K, or not running)
    pub b: Option<f32>,
}

/// Whole machine: CPU is % of the whole machine, Mem/Swap are bytes, Io/Net are bytes/second, Gpu is the busiest card.
fn machine(s: &Snapshot) -> [(Metric, Option<f32>); 6] {
    let y = &s.sys;
    let finite = |v: &f32| v.is_finite();
    let (read, write) = y.disk_io();
    let io = read + write;
    let phys = y.nets.iter().filter(|n| n.kind == NetKind::Phys);
    let net = phys.flat_map(|n| [n.rx, n.tx]).filter(finite).sum::<f32>();
    let gpu = y.gpus.iter().filter(|g| !g.asleep).map(|g| g.util).filter(finite).reduce(f32::max);
    [
        (Metric::Cpu, Some(y.cpu.total).filter(finite)),
        (Metric::Mem, Some(y.mem.total.saturating_sub(y.mem.avail) as f32)),
        (Metric::Swap, Some(y.mem.swap_used as f32)),
        (Metric::Io, Some(io).filter(finite)),
        (Metric::Net, Some(net).filter(finite)),
        (Metric::Gpu, gpu),
    ]
}

/// An app's measurements with the "significant" threshold of each kind. CPU is % of one core, Mem includes swap.
fn measures(a: &App) -> [(Metric, f32, Option<f32>); 5] {
    const KIB: f32 = 1024.0;
    let ok = |v: f32| Some(v).filter(|v| v.is_finite());
    [
        (Metric::Cpu, 5.0, ok(a.cpu)),
        (Metric::Mem, 32.0 * KIB * KIB, Some(a.mem.saturating_add(a.swap) as f32)),
        // When I/O cannot be read, a 0 is fake.
        (Metric::Io, 256.0 * KIB, ok(a.io_r + a.io_w).filter(|_| a.io_cov != Cov::None)),
        (Metric::Net, 64.0 * KIB, ok(a.net_rx + a.net_tx)),
        (Metric::Gpu, 3.0, ok(a.gpu)),
    ]
}

/// The largest value an app NOT in `s` could have had, per metric of `measures`. The live snapshot has every
/// app, so absent means 0. A history snapshot keeps only the top K, so absent means no more than the app ranked k-th.
fn ceilings(s: &Snapshot) -> [f32; 5] {
    if s.rest.apps == 0 {
        return [0.0; 5];
    }
    let rows: Vec<_> = s.apps.iter().map(measures).collect();
    // Number of slots of each metric in `top_k`. GPU has no slots of its own, so nothing better than 0 is known.
    let mut quota = [(0, 12), (1, 12), (2, 4), (3, 4), (4, usize::MAX)].into_iter();
    std::array::from_fn(|_| {
        let Some((i, k)) = quota.next() else { return 0.0 };
        let mut v: Vec<f32> = rows.iter().filter_map(|r| r.get(i)?.2).collect();
        v.sort_unstable_by(|a, b| b.total_cmp(a));
        v.get(k - 1).copied().unwrap_or(0.0)
    })
}

/// Whole-machine rows first (every metric, except Gpu when neither side has it), then the apps that changed
/// significantly. Metrics have different units, so sort by |b − a| divided by that metric's threshold, descending.
/// When one side is absent only the certain part of the change counts: what exceeds that side's `ceilings`.
pub fn diff(a: &Snapshot, b: &Snapshot) -> Vec<DiffRow> {
    let none: Str = "".into();
    let mut rows: Vec<DiffRow> = machine(a)
        .into_iter()
        .zip(machine(b))
        .filter(|((m, a), (_, b))| *m != Metric::Gpu || a.is_some() || b.is_some())
        .map(|((metric, a), (_, b))| DiffRow { key: None, name: none.clone(), metric, a, b })
        .collect();

    // BTreeMap so rows with tied scores always come out in the same order (by key).
    let mut apps: BTreeMap<&str, [Option<&App>; 2]> = BTreeMap::new();
    for (side, snap) in [a, b].into_iter().enumerate() {
        for app in snap.apps.iter() {
            if let Some(slot) = apps.entry(&app.key).or_default().get_mut(side) {
                *slot = Some(app);
            }
        }
    }
    let (top_a, top_b) = (ceilings(a), ceilings(b));
    let mut scored = Vec::new();
    for [x, y] in apps.into_values() {
        let Some(app) = y.or(x) else { continue };
        let (mx, my) = (x.map(measures), y.map(measures));
        for (i, (metric, threshold, _)) in measures(app).into_iter().enumerate() {
            let value = |m: &Option<[(Metric, f32, Option<f32>); 5]>| m.and_then(|m| m.get(i).and_then(|r| r.2));
            let (va, vb) = (value(&mx), value(&my));
            let change = match (va, vb) {
                (Some(va), Some(vb)) => (vb - va).abs(),
                (None, Some(v)) => v - top_a.get(i).copied().unwrap_or(0.0),
                (Some(v), None) => v - top_b.get(i).copied().unwrap_or(0.0),
                (None, None) => 0.0,
            };
            let score = change / threshold;
            if score >= 1.0 {
                let (key, name) = (Some(app.key.clone()), app.name.clone());
                scored.push((score, DiffRow { key, name, metric, a: va, b: vb }));
            }
        }
    }
    scored.sort_by(|x, y| y.0.total_cmp(&x.0));
    rows.extend(scored.into_iter().take(DIFF_APPS).map(|(_, row)| row));
    rows
}

/// Linear regression of `ys` spaced `dx` apart: (slope per unit of x, r²).
/// Fewer than 2 points, constant `ys`, `dx` not positive, or a non-finite number: (0, 0).
pub fn linreg(ys: &[f32], dx: f32) -> (f32, f32) {
    let n = ys.len() as f64;
    if ys.len() < 2 || !(dx > 0.0 && dx.is_finite()) {
        return (0.0, 0.0);
    }
    let mean_i = (n - 1.0) / 2.0;
    let mean_y = ys.iter().map(|&y| f64::from(y)).sum::<f64>() / n;
    let (mut sxy, mut syy) = (0.0, 0.0);
    for (i, &y) in ys.iter().enumerate() {
        let d = f64::from(y) - mean_y;
        sxy += (i as f64 - mean_i) * d;
        syy += d * d;
    }
    let sxx = n * (n * n - 1.0) / 12.0; // sum of (i − mean)² over 0..n
    let slope = (sxy / sxx / f64::from(dx)) as f32;
    let r2 = (sxy * sxy / (sxx * syy)) as f32;
    // NaN/infinity in `ys` breaks both; with constant ys, r² is 0/0.
    if slope.is_finite() && r2.is_finite() { (slope, r2.min(1.0)) } else { (0.0, 0.0) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::fake;
    use crate::i18n::{Arg, Msg};
    use crate::model::*;
    use std::collections::HashSet;
    use std::time::Instant;

    impl History {
        /// Bytes held: each allocation counted once, an Arc adds 16 bytes for its two counters.
        /// The allocator's rounding is not counted.
        pub fn bytes(&self) -> usize {
            let mut seen = HashSet::new();
            let mut total = size_of::<Self>() + self.ring.capacity() * size_of::<Snapshot>();
            for s in self.ring.iter().chain(&self.live) {
                total += heap_bytes(s, &mut seen);
            }
            total += self.times.capacity() * size_of::<f64>() + self.leak.capacity() * size_of::<(Str, Series)>();
            for (key, series) in &self.leak {
                total += series.points.capacity() * size_of::<(f32, u32)>();
                total += arc_bytes(key, &mut seen) + arc_bytes(&series.name, &mut seen);
            }
            // `found` shares the Arc with its series, so there is nothing more.
            total
        }
    }

    /// Size of the Arc allocation if not counted yet, else 0.
    fn arc_bytes<T: ?Sized>(a: &Arc<T>, seen: &mut HashSet<usize>) -> usize {
        if seen.insert(Arc::as_ptr(a).cast::<u8>() as usize) { 2 * size_of::<usize>() + size_of_val(&**a) } else { 0 }
    }

    fn heap_bytes(s: &Snapshot, seen: &mut HashSet<usize>) -> usize {
        let y = &s.sys;
        let v = &s.verdict;
        let mut n = y.cpu.cores.capacity() * size_of::<crate::model::Core>()
            + y.disks.capacity() * size_of::<crate::model::Disk>()
            + y.nets.capacity() * size_of::<crate::model::Net>()
            + y.gpus.capacity() * size_of::<crate::model::Gpu>()
            + v.detail.capacity() * size_of::<Msg>()
            + v.detail.iter().chain([&v.line]).map(|m| m.args.capacity() * size_of::<(&str, Arg)>()).sum::<usize>();
        let mut add = |a: &Str| n += arc_bytes(a, seen);
        add(&y.cpu.model);
        y.disks.iter().for_each(|d| add(&d.name));
        y.nets.iter().for_each(|d| add(&d.name));
        y.gpus.iter().for_each(|d| add(&d.name));
        v.focus.iter().for_each(&mut add);
        y.mounts.iter().for_each(|m| [&m.dev, &m.at, &m.fs].into_iter().for_each(&mut add));
        y.sensors.iter().for_each(|x| add(&x.label));
        s.procs.iter().for_each(|p| [&p.user, &p.name, &p.cmd, &p.app].into_iter().for_each(&mut add));
        for a in s.apps.iter() {
            add(&a.key);
            add(&a.name);
            a.units.iter().for_each(|u| [&u.name, &u.cg].into_iter().for_each(&mut add));
        }
        n += arc_bytes(&y.mounts, seen) + arc_bytes(&y.sensors, seen);
        n += arc_bytes(&s.procs, seen) + arc_bytes(&s.apps, seen);
        n += s.apps.iter().map(|a| arc_bytes(&a.units, seen)).sum::<usize>();
        n
    }

    fn snap(seq: u64, busy: &[f32]) -> Snapshot {
        let mut s = Snapshot { seq, ..Snapshot::default() };
        s.sys.cpu.cores = busy.iter().map(|&busy| Core { busy, ..Core::default() }).collect();
        s
    }

    fn proc(pid: i32, cpu: f32, mem: u64, io: f32, net: f32) -> Proc {
        Proc { key: ProcKey { pid, start: 1 }, cpu, mem, io_w: io, net_tx: net, ..Proc::default() }
    }

    fn pids(s: &Snapshot) -> Vec<i32> {
        s.procs.iter().map(|p| p.key.pid).collect()
    }

    #[test]
    fn top_k_union_order_and_rest() {
        // pid 100 down to 1: the 48 largest pids are split over four criteria, the first 52 pids are background.
        let procs: Vec<Proc> = (1..=100)
            .map(|pid| match pid {
                85..=100 => proc(pid, 50.0, 1, 0.0, 0.0),
                69..=84 => proc(pid, 0.0, 1000, 0.0, 0.0),
                61..=68 => proc(pid, 0.0, 1, 9.0, 0.0),
                53..=60 => proc(pid, 0.0, 1, 0.0, 9.0),
                _ => proc(pid, 0.5, 2, 0.0, 0.0),
            })
            .collect();
        let apps: Vec<App> = (0..40)
            .map(|i| App {
                key: format!("a{i:02}").into(),
                cpu: if i >= 28 { 10.0 } else { 0.0 },
                mem: if (16..28).contains(&i) { 100 } else { 1 },
                io_r: if (12..16).contains(&i) { 5.0 } else { 0.0 },
                net_rx: if (8..12).contains(&i) { 5.0 } else { 0.0 },
                ..App::default()
            })
            .collect();
        let full = Snapshot { procs: procs.into(), apps: apps.into(), ..Snapshot::default() };
        let cut = top_k(&full);
        // The background's mem=2 beats the other groups' mem=1 but misses the mem top 16 (16 copies of 1000 fill it).
        assert_eq!(pids(&cut), (53..=100).collect::<Vec<_>>());
        assert_eq!((cut.rest.procs, cut.rest.cpu, cut.rest.mem), (52, 26.0, 104));
        let keys: Vec<&str> = cut.apps.iter().map(|a| &*a.key).collect();
        assert_eq!(keys, (8..40).map(|i| format!("a{i:02}")).collect::<Vec<_>>());
        assert_eq!(cut.rest.apps, 8);
    }

    #[test]
    fn top_k_overlap_and_nan() {
        // A process leading all four criteria is kept only once; NaN ranks like 0.
        let mut procs: Vec<Proc> = (1..=60).map(|pid| proc(pid, f32::NAN, 0, f32::NAN, 0.0)).collect();
        procs[59] = proc(60, 99.0, 99, 99.0, 99.0);
        let cut = top_k(&Snapshot { procs: procs.into(), ..Snapshot::default() });
        // The rest use nothing, so they take no slot.
        assert_eq!(pids(&cut), [60]);
        assert_eq!((cut.rest.procs, cut.rest.cpu, cut.rest.mem), (59, 0.0, 0));
    }

    #[test]
    fn push_reuses_cut_and_frees_old_live() {
        let procs: Arc<[Proc]> = (1..=60).map(|pid| proc(pid, pid as f32, 0, 0.0, 0.0)).collect();
        let apps: Arc<[App]> = vec![App::default()].into();
        let mk = |seq| Snapshot { seq, procs: procs.clone(), apps: apps.clone(), ..Snapshot::default() };
        let mut h = History::new();
        h.push(mk(1));
        h.push(mk(2));
        let (new, old) = (h.get(0).unwrap(), h.get(1).unwrap());
        assert!(Arc::ptr_eq(&new.procs, &old.procs) && Arc::ptr_eq(&new.apps, &old.apps));
        assert_eq!((new.seq, new.rest.procs), (2, old.rest.procs));
        assert_eq!(h.live().unwrap().procs.len(), 60);
        h.push(Snapshot { seq: 3, ..Snapshot::default() });
        assert_eq!(Arc::strong_count(&procs), 1, "the old live snapshot is still held");
        assert_eq!(h.get(0).unwrap().rest.procs, 0);
    }

    #[test]
    fn at_seq_inside_outside_rotated() {
        let mut h = History::new();
        assert!(h.at_seq(0).is_none() && h.get(0).is_none() && h.live().is_none());
        for seq in [10, 11, 15, 20] {
            h.push(snap(seq, &[]));
        }
        assert_eq!(h.at_seq(15).map(|s| s.seq), Some(15));
        for seq in [0, 9, 12, 19, 21, u64::MAX] {
            assert!(h.at_seq(seq).is_none(), "{seq}");
        }
        assert!(h.get(4).is_none() && h.get(usize::MAX).is_none());

        let mut h = History::new();
        for seq in 1..=CAP as u64 + 5 {
            h.push(snap(seq, &[]));
        }
        assert_eq!(h.len(), CAP);
        assert!(h.at_seq(5).is_none());
        assert_eq!(h.at_seq(6).map(|s| s.seq), Some(6));
        assert_eq!(h.at_seq(3605).map(|s| s.seq), Some(3605));
        assert!(h.at_seq(3606).is_none());
        assert_eq!(h.get(CAP - 1).map(|s| s.seq), Some(6));
    }

    #[test]
    fn core_rows_max_gap_anchor() {
        let mut h = History::new();
        let (mut out, mut ser) = (vec![9u8], vec![9.0]);
        assert_eq!(h.core_rows(0, 10, 2, &mut out), 0);
        h.series(|_| 1.0, 0, 10, 2, &mut ser);
        assert!(out.is_empty() && ser.is_empty());

        // groups with per_row=2: {1} {2,3} {4,5} {6,7}
        for (seq, a, b) in
            [(1, 10.0, 0.0), (2, 100.0, 20.0), (3, 50.0, 200.0), (4, 30.0, 30.0), (5, 40.0, 40.0), (6, 0.0, f32::NAN)]
        {
            let mut s = snap(seq, &[a, b]);
            s.gap = seq == 4;
            h.push(s);
        }
        h.push(snap(7, &[20.0, -5.0]));
        assert_eq!(h.core_rows(0, 10, 2, &mut out), 2);
        // 20% = 50.8 -> 51; 100% and >100% -> 254; gap -> 255; 10% = 25.4 -> 25
        let full = vec![51, 0, 255, 255, 254, 254, 25, 0];
        assert_eq!(out, full);
        let core0 = |s: &Snapshot| s.sys.cpu.cores[0].busy;
        h.series(core0, 0, 10, 2, &mut ser);
        assert_eq!(ser, [20.0, 40.0, 100.0, 10.0]);

        // back0 in the middle of a group still takes the whole group; rows truncates.
        h.core_rows(1, 2, 2, &mut out);
        assert_eq!(out, full[..4]);
        h.core_rows(2, 1, 2, &mut out);
        assert_eq!(out, full[2..4]);
        h.core_rows(7, 10, 2, &mut out);
        assert!(out.is_empty());
        h.core_rows(0, 2, 0, &mut out); // per_row 0 counts as 1
        assert_eq!(out, [51, 0, 0, 0]);

        // One more tick: it opens a new group, the old rows stay the same.
        h.push(snap(8, &[60.0, 60.0]));
        h.core_rows(0, 10, 2, &mut out);
        assert_eq!(out[..2], [152, 152]);
        assert_eq!(out[2..], full);
    }

    #[test]
    fn core_rows_stable_across_rotation() {
        let mut h = History::new();
        let mk = |seq: u64| snap(seq, &[(seq * 7 % 101) as f32]);
        for seq in 3..CAP as u64 + 10 {
            h.push(mk(seq));
        }
        let (mut a, mut b) = (Vec::new(), Vec::new());
        h.core_rows(0, 100, 5, &mut a);
        h.push(mk(CAP as u64 + 10));
        h.core_rows(0, 101, 5, &mut b);
        // 3609 and 3610 are in different groups (3610 = 722*5).
        assert_eq!(b[1..], a[..]);
    }

    #[test]
    fn bytes_hand_count() {
        let s = |x: &str| -> Str { x.into() };
        let arc = |len: usize| 16 + len;
        let procs: Arc<[Proc]> = [1, 2]
            .map(|_| Proc { name: s("ab"), cmd: s("abc"), app: s("a"), user: s("u"), mem: 1, ..Proc::default() })
            .into();
        let apps: Arc<[App]> = vec![App {
            key: s("k"),
            name: s("nn"),
            units: vec![Unit { name: s("x"), cg: s("/x") }].into(),
            mem: 1,
            ..App::default()
        }]
        .into();
        let mounts: Arc<[Mount]> = vec![Mount { dev: s("d"), at: s("/"), fs: s("fs"), ..Mount::default() }].into();
        let sensors: Arc<[Sensor]> = vec![Sensor { label: s("t"), ..Sensor::default() }].into();
        let (model, disk, net, gpu) = (s("M"), s("sda"), s("lo"), s("g"));
        let mk = |seq| {
            let mut x = snap(seq, &[1.0, 2.0]);
            x.sys.cpu.model = model.clone();
            x.sys.disks = vec![Disk { name: disk.clone(), ..Disk::default() }];
            x.sys.nets = vec![Net { name: net.clone(), ..Net::default() }];
            x.sys.gpus = vec![Gpu { name: gpu.clone(), ..Gpu::default() }];
            x.sys.mounts = mounts.clone();
            x.sys.sensors = sensors.clone();
            x.procs = procs.clone();
            x.apps = apps.clone();
            x.verdict.line = Msg::new("ab");
            x.verdict.detail = vec![Msg::new("cde").with("n", Arg::Count(1))];
            x.verdict.focus = Some(apps[0].key.clone());
            x
        };
        let mut h = History::new();
        h.push(mk(1));
        h.push(mk(2));

        // Three "snapshots" own heap of their own: 2 history copies and the live one.
        let per_snap = 2 * size_of::<Core>() + size_of::<Disk>() + size_of::<Net>() + size_of::<Gpu>();
        // Strings: M sda lo g | d / fs t | 2 × (ab abc a u) | k nn x /x
        let strs = arc(1)
            + arc(3)
            + arc(2)
            + arc(1)
            + arc(1)
            + arc(1)
            + arc(2)
            + arc(1)
            + 2 * (arc(2) + arc(3) + arc(1) + arc(1))
            + arc(1)
            + arc(2)
            + arc(1)
            + arc(2);
        // procs and apps: the live snapshot and one trimmed copy shared by the two ticks; units shared by both.
        let slices = arc(size_of::<Mount>())
            + arc(size_of::<Sensor>())
            + arc(size_of::<Unit>())
            + 2 * arc(2 * size_of::<Proc>())
            + 2 * arc(size_of::<App>());
        // Verdict sentence: the key is a static string, the heap has only one `Msg` per snapshot and its argument
        // buffer. The live snapshot keeps the original capacity, the two history copies are clones so they fit
        // exactly one value.
        let live_args = Msg::new("cde").with("n", Arg::Count(1)).args.capacity();
        let msgs = 3 * size_of::<Msg>() + (live_args + 2) * size_of::<(&str, Arg)>();
        let want = size_of::<History>() + CAP * size_of::<Snapshot>() + 3 * per_snap + strs + slices + msgs;
        assert_eq!(h.bytes(), want);
    }

    #[test]
    fn budget() {
        let s = |x: String| -> Str { x.into() };
        let user: Str = "lan".into();
        let keys: Vec<Str> = (0..250).map(|i| s(format!("app:org.example.application-{i:03}"))).collect();
        let base_procs: Vec<Proc> = (0..1300)
            .map(|i| {
                // The four criteria fall into four disjoint groups: the trimmed copy is a full 48, the worst case.
                let mut p = proc(i, 0.1, 1 << 20, 0.0, 0.0);
                match i % 27 {
                    0 if i < 432 => p.cpu = 50.0,
                    1 if i < 432 => p.mem = 1 << 30,
                    2 if i < 216 => p.io_w = 1e6,
                    3 if i < 216 => p.net_tx = 1e6,
                    _ => {}
                }
                p.user = user.clone();
                p.name = s(format!("process-{i:05}"));
                p.cmd = s(format!("/usr/lib/example/process-{i:05} --{}", "x".repeat(200)));
                p.app = keys[i as usize % 250].clone();
                p
            })
            .collect();
        let base_apps: Vec<App> = (0..250)
            .map(|i| App {
                key: keys[i].clone(),
                name: s(format!("App number {i}")),
                units: vec![Unit { name: s(format!("app-{i}.scope")), cg: s(format!("/user.slice/app-{i}.scope")) }]
                    .into(),
                cpu: if i < 12 { 50.0 } else { 0.1 },
                mem: if (12..24).contains(&i) { 1 << 30 } else { 1 << 20 },
                io_r: if (24..28).contains(&i) { 1e6 } else { 0.0 },
                net_rx: if (28..32).contains(&i) { 1e6 } else { 0.0 },
                ..App::default()
            })
            .collect();
        let template = fake(1).live.unwrap();

        let mut h = History::new();
        let mut lists: (Arc<[Proc]>, Arc<[App]>) = Default::default();
        let mut times = Vec::new();
        for seq in 1..=CAP as u64 {
            let fresh = seq % 2 == 1;
            if fresh {
                lists = (base_procs.clone().into(), base_apps.clone().into());
            }
            let mut x = Snapshot { seq, dt: 1.0, sys: template.sys.clone(), ..Snapshot::default() };
            (x.procs, x.apps) = lists.clone();
            x.verdict.line = Msg::new("a").with("x", Arg::Pct(12.0));
            x.verdict.detail = vec![Msg::new("b").with("x", Arg::Bytes(1)).with("y", Arg::Bytes(2)); 4];
            let at = Instant::now();
            h.push(x);
            if fresh {
                times.push(at.elapsed());
            }
        }
        times.sort();
        println!(
            "push 1300 processes (new trimmed snapshot): median {:?}, p99 {:?}; bytes() = {:.1} MiB",
            times[times.len() / 2],
            times[times.len() * 99 / 100],
            h.bytes() as f64 / (1 << 20) as f64
        );
        assert_eq!((h.leak.len(), h.times.len()), (250, LEAK_CAP));
        assert!(h.leak.values().all(|s| s.points.len() == LEAK_CAP));
        let old = h.get(0).unwrap();
        assert_eq!((old.procs.len(), old.apps.len(), old.rest.procs, old.rest.apps), (PROC_K, 32, 1252, 218));
        assert!(h.bytes() <= 32 << 20, "{}", h.bytes());
    }

    #[test]
    fn fake_is_consistent() {
        assert_eq!(fake(0).len(), 0);
        let h = fake(400);
        assert_eq!(h.len(), 400);
        let live = h.live().unwrap();
        assert_eq!((live.procs.len(), live.apps.len(), live.sys.cpu.cores.len()), (60, 20, 32));
        assert_eq!(live.apps.iter().map(|a| a.n_procs).sum::<u32>(), 60);
        assert!(live.procs.windows(2).all(|w| w[0].key.pid < w[1].key.pid));
        assert!(live.procs.iter().all(|p| live.apps.iter().any(|a| a.key == p.app)));
        // The parent must be a process of the same app (except roots hanging under pid 1, 2).
        assert!(
            live.procs.iter().all(|p| p.ppid <= 2 || live.procs.iter().any(|q| q.key.pid == p.ppid && q.app == p.app))
        );
        let names: HashSet<&str> = live.procs.iter().map(|p| &*p.name).collect();
        assert_eq!(names.len(), 60);
        assert_eq!(live.sys.cov.io_procs.0 as usize, live.procs.iter().filter(|p| p.io_ok).count());
        // Free RAM changes gradually, no jumps.
        assert!(
            (1..400).all(|b| h.get(b).unwrap().sys.mem.avail.abs_diff(h.get(b - 1).unwrap().sys.mem.avail) < 1 << 30)
        );
        assert!(h.get(0).unwrap().rest.procs > 0);
        let all: Vec<&Snapshot> = (0..400).filter_map(|b| h.get(b)).collect();
        for level in [Level::Ok, Level::Note, Level::Warn, Level::Crit] {
            assert!(all.iter().any(|s| s.verdict.level == level), "{level:?}");
        }
        assert_eq!(all.iter().filter(|s| s.gap).count(), 4);
        assert!(all.iter().any(|s| s.sys.cpu.throttle_ms > 100.0));
        assert!(all.iter().any(|s| s.sys.cpu.cores.iter().any(|c| c.busy == 100.0)));
        // Deterministic: building twice gives the same numbers.
        let again = fake(400);
        assert_eq!(format!("{:?}", again.live()), format!("{:?}", h.live()));
    }

    fn causes(list: &[(Cause, usize)]) -> History {
        let mut h = History::new();
        let mut seq = 0;
        for &(cause, n) in list {
            for _ in 0..n {
                seq += 1;
                let mut s = snap(seq, &[]);
                s.verdict.cause = cause;
                s.verdict.level = if cause == Cause::Fine { Level::Ok } else { Level::Warn };
                h.push(s);
            }
        }
        h
    }

    #[test]
    fn events_hold_and_flicker() {
        use Cause::{Fine, Io, Memory, Warmup};
        assert!(History::new().events().is_empty());
        // An initial stretch after Warmup that is fine is not an event; an ongoing problem is.
        assert!(causes(&[(Warmup, 2), (Fine, 10)]).events().is_empty());
        assert_eq!(causes(&[(Warmup, 2), (Io, 3)]).events(), [(3, Level::Warn, Io)]);
        assert!(causes(&[(Memory, 10)]).events().is_empty());
        // The run of 2 is dropped and the Fine stretches on both sides merge into one.
        assert!(causes(&[(Fine, 5), (Memory, 2), (Fine, 5)]).events().is_empty());
        let mut flicker = vec![(Fine, 5)];
        flicker.extend([(Memory, 1), (Io, 2), (Memory, 2), (Fine, 1)].repeat(10));
        assert!(causes(&flicker).events().is_empty());
        // Only shows after 3 in a row, carrying the first seq of the run; going back to Fine is also an event.
        assert!(causes(&[(Fine, 5), (Memory, 2)]).events().is_empty());
        assert_eq!(causes(&[(Fine, 5), (Memory, 3)]).events(), [(6, Level::Warn, Memory)]);
        assert_eq!(
            causes(&[(Fine, 5), (Memory, 4), (Fine, 2), (Memory, 3), (Fine, 3)]).events(),
            [(6, Level::Warn, Memory), (15, Level::Ok, Fine)]
        );
    }

    #[test]
    fn events_merge_a_flapping_note_and_show_escalation() {
        use Cause::{Fine, Thermal};
        use Level::{Crit, Note, Ok};
        let run = |runs: &[(Cause, Level, usize)]| {
            let mut h = History::new();
            let all = runs.iter().flat_map(|&(c, l, n)| std::iter::repeat_n((c, l), n));
            for (i, (cause, level)) in all.enumerate() {
                let mut s = snap(i as u64 + 1, &[]);
                (s.verdict.cause, s.verdict.level) = (cause, level);
                h.push(s);
            }
            h.events()
        };
        // Hot for 10 seconds, calm for 59, repeated: one mark. Only 60 full calm seconds add a "fine" mark, dated from
        // when the calm began.
        let mut flap = vec![(Fine, Ok, 5)];
        flap.extend([(Thermal, Note, 10), (Fine, Ok, 59)].repeat(5));
        assert_eq!(run(&flap), [(6, Note, Thermal)]);
        flap.push((Fine, Ok, 1));
        assert_eq!(run(&flap), [(6, Note, Thermal), (292, Ok, Fine)]);
        // Getting worse adds a mark, getting better does not. After a heavy level, 3 fine seconds are enough.
        let up = [(Fine, Ok, 5), (Thermal, Note, 10), (Thermal, Crit, 5), (Thermal, Note, 9), (Fine, Ok, 3)];
        assert_eq!(run(&up), [(6, Note, Thermal), (16, Crit, Thermal), (30, Ok, Fine)]);
    }

    #[test]
    fn events_of_fake() {
        use Cause::{Fine, Memory, Quota, Thermal};
        // seq = 900 − age; the oldest stretch (Ok) is not an event.
        assert_eq!(
            fake(900).events(),
            [
                (601, Level::Note, Quota),
                (677, Level::Ok, Fine),
                (741, Level::Crit, Thermal),
                (801, Level::Ok, Fine),
                (861, Level::Warn, Memory),
            ]
        );
    }

    #[test]
    #[ignore = "timing, run with --release --ignored"]
    fn events_cost() {
        let h = fake(CAP);
        let at = Instant::now();
        for _ in 0..1000 {
            std::hint::black_box(h.events());
        }
        println!("events() over {CAP} snapshots: {:?}", at.elapsed() / 1000);
    }

    const M: u64 = 1 << 20;

    fn app(key: &str) -> App {
        App { key: key.into(), name: key.to_uppercase().into(), io_cov: Cov::Full, ..App::default() }
    }

    fn with_apps(apps: Vec<App>) -> Snapshot {
        Snapshot { apps: apps.into(), ..Snapshot::default() }
    }

    fn app_rows(rows: &[DiffRow]) -> Vec<(&str, Metric, Option<f32>, Option<f32>)> {
        rows.iter().filter_map(|r| Some((r.key.as_deref()?, r.metric, r.a, r.b))).collect()
    }

    #[test]
    fn diff_absent_from_top_k_is_not_zero() {
        let cpu = |key: &str, cpu: f32| App { cpu, ..app(key) };
        // History copy: 12 apps from 20 to 31%, with 100 more apps cut. An app absent back then used no more than 20%.
        let mut old = with_apps((0..12).map(|i| cpu(&format!("k{i:02}"), 20.0 + i as f32)).collect());
        old.rest.apps = 100;
        let mut now: Vec<App> = old.apps.to_vec();
        now.extend([cpu("maybe", 22.0), cpu("grown", 80.0)]);
        let now = with_apps(now);
        // 22% is only certainly 2 points more than back then, under the threshold of 5. 80% certainly went up.
        let want = [("grown", Metric::Cpu, None, Some(80.0))];
        assert_eq!(app_rows(&diff(&old, &now)), want);
        // In a snapshot with every app, absent means not running: both are real changes.
        old.rest.apps = 0;
        assert_eq!(app_rows(&diff(&old, &now)).len(), 2);
    }

    #[test]
    fn diff_machine_rows() {
        let mut a = snap(1, &[]);
        a.sys.cpu.total = 10.0;
        a.sys.mem = Mem { total: 100, avail: 30, swap_used: 7, ..Mem::default() };
        a.sys.disks = vec![
            Disk { read: 1.0, write: 2.0, ..Disk::default() },
            Disk { read: f32::NAN, write: 4.0, ..Disk::default() },
        ];
        a.sys.nets = [(NetKind::Phys, 10.0), (NetKind::Virt, 500.0), (NetKind::Tunnel, 500.0), (NetKind::Phys, 3.0)]
            .map(|(kind, rx)| Net { kind, rx, tx: 1.0, ..Net::default() })
            .into();
        let mut b = a.clone();
        b.sys.cpu.total = f32::NAN;
        b.sys.mem.avail = 200; // larger than total: must not overflow
        b.sys.gpus = vec![Gpu { util: 20.0, ..Gpu::default() }, Gpu { util: 70.0, ..Gpu::default() }];
        let got: Vec<_> = diff(&a, &b).into_iter().map(|r| (r.key, r.name.len(), r.metric, r.a, r.b)).collect();
        let row = |m, a, b| (None, 0, m, a, b);
        assert_eq!(
            got,
            [
                row(Metric::Cpu, Some(10.0), None),
                row(Metric::Mem, Some(70.0), Some(0.0)),
                row(Metric::Swap, Some(7.0), Some(7.0)),
                row(Metric::Io, Some(7.0), Some(7.0)),
                row(Metric::Net, Some(15.0), Some(15.0)),
                row(Metric::Gpu, None, Some(70.0)),
            ]
        );
        assert_eq!(diff(&a, &a).len(), 5, "no GPU means no Gpu row");
        // A sleeping card has no number, which is not 0%.
        b.sys.gpus.iter_mut().for_each(|g| (g.util, g.asleep) = (0.0, true));
        assert_eq!(diff(&b, &b).len(), 5);
    }

    #[test]
    fn diff_apps_threshold_order_and_missing() {
        // Just below the threshold on every metric: no rows.
        let low = App { cpu: 4.9, mem: 31 * M, io_r: 255.0 * 1024.0, net_rx: 63.0 * 1024.0, gpu: 2.9, ..app("a") };
        assert!(app_rows(&diff(&with_apps(vec![app("a")]), &with_apps(vec![low]))).is_empty());

        // mem + swap are added together: 16 + 16 MiB just reaches the threshold (score 1).
        let a = with_apps(vec![app("m"), App { cpu: 100.0, ..app("gone") }, App { cpu: 8.0, ..app("x") }]);
        let b = with_apps(vec![
            App { mem: 16 * M, swap: 16 * M, ..app("m") },
            App { cpu: 8.0, gpu: 30.0, ..app("x") }, // gpu: score 10
            App { io_w: 512.0 * 1024.0, net_tx: f32::NAN, ..app("new") }, // score 2
        ]);
        assert_eq!(
            app_rows(&diff(&a, &b)),
            [
                ("gone", Metric::Cpu, Some(100.0), None), // score 20
                ("x", Metric::Gpu, Some(0.0), Some(30.0)),
                ("new", Metric::Io, None, Some(512.0 * 1024.0)),
                ("m", Metric::Mem, Some(0.0), Some((32 * M) as f32)),
            ]
        );
        let rows = diff(&a, &b);
        let gone = rows.iter().find(|r| r.key.as_deref() == Some("gone")).unwrap();
        assert_eq!(&*gone.name, "GONE");

        // Snapshots with every app and trimmed ones both give None when absent; with io_cov None the I/O is not 0.
        let mut cut = with_apps(vec![]);
        cut.rest.apps = 3;
        let y = with_apps(vec![App { cpu: f32::NAN, io_r: 1e9, io_cov: Cov::None, mem: 64 * M, ..app("y") }]);
        for other in [with_apps(vec![]), cut] {
            assert_eq!(app_rows(&diff(&other, &y)), [("y", Metric::Mem, None, Some((64 * M) as f32))]);
        }
    }

    #[test]
    fn diff_one_app_many_metrics() {
        let b = with_apps(vec![App { cpu: 50.0, mem: 64 * M, ..app("a") }]);
        assert_eq!(
            app_rows(&diff(&with_apps(vec![app("a")]), &b)),
            [("a", Metric::Cpu, Some(0.0), Some(50.0)), ("a", Metric::Mem, Some(0.0), Some((64 * M) as f32))]
        );
    }

    #[test]
    fn diff_caps_app_rows() {
        let b = with_apps((1..=50).map(|i| App { cpu: 5.0 * i as f32, ..app(&format!("a{i:02}")) }).collect());
        let rows = diff(&with_apps(vec![]), &b);
        let got = app_rows(&rows);
        assert_eq!((got.len(), got[0].0, got[39].0), (40, "a50", "a11"));
    }

    #[test]
    fn linreg_hand() {
        assert_eq!(linreg(&[1.0, 3.0, 5.0, 7.0], 0.5), (4.0, 1.0));
        // x = 0,1,2,3; y = 1,3,2,4: Sxy = 4, Sxx = 5, Syy = 5.
        let (slope, r2) = linreg(&[1.0, 3.0, 2.0, 4.0], 1.0);
        assert!((slope - 0.8).abs() < 1e-6 && (r2 - 0.64).abs() < 1e-6, "{slope} {r2}");
        // Large numbers: computed in f64, so the slope is not lost.
        let big: Vec<f32> = (0..100).map(|i| 1e10 + (i * 4096) as f32).collect();
        assert_eq!(linreg(&big, 1.0), (4096.0, 1.0));
        for (ys, dx) in [
            (&[][..], 1.0),
            (&[5.0][..], 1.0),
            (&[5.0, 5.0, 5.0][..], 1.0),
            (&[1.0, f32::NAN, 3.0][..], 1.0),
            (&[1.0, f32::INFINITY][..], 1.0),
            (&[1.0, 2.0][..], 0.0),
            (&[1.0, 2.0][..], -1.0),
            (&[1.0, 2.0][..], f32::NAN),
            (&[0.0, f32::MAX][..], 1e-30),
        ] {
            assert_eq!(linreg(ys, dx), (0.0, 0.0), "{ys:?} {dx}");
        }
    }

    const DT: f32 = 1.0;

    /// Pushes enough snapshots to take `samples` leak samples; `apps(i)` is the app list at sample `i` (from 0).
    /// Returns the sample numbers (counted from 1) after which `leak()` has a result.
    fn feed(h: &mut History, samples: usize, dt: f32, apps: impl Fn(usize) -> Vec<App>) -> Vec<usize> {
        let mut hits = Vec::new();
        for i in 0..samples {
            let list: Arc<[App]> = apps(i).into();
            for _ in 0..LEAK_EVERY {
                let seq = h.get(0).map_or(1, |s| s.seq + 1);
                h.push(Snapshot { seq, dt, apps: list.clone(), ..Snapshot::default() });
            }
            if h.leak().is_some() {
                hits.push(i + 1);
            }
        }
        hits
    }

    fn holds(key: &str, mib: f64, n_procs: u32) -> App {
        App { mem: (mib * M as f64) as u64, n_procs, ..app(key) }
    }

    #[test]
    fn leak_linear_exact() {
        // 1 GiB, plus 4 MiB per sample; the half that sits in swap still counts.
        let grow = |i: usize| {
            let swap = 4 * M * i as u64;
            vec![App { mem: 1024 * M, swap, n_procs: 1, ..app("a") }, holds("still", 9000.0, 1)]
        };
        let mut h = History::new();
        assert!(feed(&mut h, 29, DT, grow).is_empty());
        let mut h = History::new();
        assert_eq!(feed(&mut h, 30, DT, grow), [30]);
        let leak = h.leak().unwrap();
        assert_eq!((&*leak.app, &*leak.name, leak.window_s, leak.eta_s), ("a", "A", 290.0, None));
        assert!((leak.rate - 4.0 * M as f32 / 10.0).abs() < 1.0, "{}", leak.rate);

        // dt of 2.5 seconds: with the same sample series the slope per second is 2.5 times smaller.
        let mut h = History::new();
        feed(&mut h, 30, 2.5, grow);
        let leak = h.leak().unwrap();
        assert_eq!(leak.window_s, 725.0);
        assert!((leak.rate - 4.0 * M as f32 / 25.0).abs() < 1.0, "{}", leak.rate);
    }

    #[test]
    fn leak_noisy_and_steepest() {
        // Deterministic noise within ±2% of the value.
        let noisy = |i: usize, step: f64| {
            let u = ((i * 7919 + 13) % 101) as f64 / 50.0 - 1.0;
            (1024.0 + step * i as f64) * (1.0 + 0.02 * u)
        };
        let mut h = History::new();
        let hits = feed(&mut h, 250, DT, |i| vec![holds("a", noisy(i, 2.0), 4), holds("b", noisy(i, 3.0), 4)]);
        assert!(hits.ends_with(&(100..=250).collect::<Vec<_>>()), "{hits:?}");
        let leak = h.leak().unwrap();
        assert_eq!((&*leak.app, leak.window_s), ("b", 1790.0));
        assert!((leak.rate / (3.0 * M as f32 / 10.0) - 1.0).abs() < 0.05, "{}", leak.rate);
    }

    #[test]
    fn leak_not_a_leak() {
        let never = |name: &str, f: &dyn Fn(usize) -> (f64, u32)| {
            let hits = feed(&mut History::new(), 240, DT, |i| {
                let (mib, n) = f(i);
                vec![holds("a", mib, n)]
            });
            assert!(hits.is_empty(), "{name}: {hits:?}");
        };
        never("flat", &|_| (2000.0, 3));
        never("sawtooth", &|i| (1024.0 + 30.0 * (i % 20) as f64, 1));
        never("single step", &|i| (if i < 60 { 1024.0 } else { 2048.0 }, 1));
        // 0.3 MiB × 179 = 54 MiB, more than 10% but under 64 MiB.
        never("under 64 MiB", &|i| (100.0 + 0.3 * i as f64, 1));
        // 1 MiB × 179 is under 10% of 4 GiB.
        never("under 10%", &|i| (4096.0 + i as f64, 1));
        never("more tabs", &|i| (100.0 * (5 + i / 10) as f64, 5 + i as u32 / 10));

        // Adding processes while each process also swells is still a leak.
        let mut h = History::new();
        feed(&mut h, 180, DT, |i| vec![holds("a", ((10 + i / 60) * (100 + 2 * i)) as f64, 10 + i as u32 / 60)]);
        assert!(h.leak().is_some());
    }

    #[test]
    fn leak_needs_mostly_rising() {
        // 30 samples, blocks of 3: up 30 MiB then down 5 MiB, alternating. r² stays high, only the 80% rule rejects it.
        let zigzag: Vec<f64> =
            [0.0, 3.0, 2.5, 5.5, 5.0, 8.0, 7.5, 10.5, 10.0, 13.0].iter().flat_map(|v| [500.0 + 10.0 * v; 3]).collect();
        let ys: Vec<f32> = zigzag.iter().map(|&v| v as f32).collect();
        assert!(linreg(&ys, 1.0).1 >= 0.9);
        let mut sorted = zigzag.clone();
        sorted.sort_by(f64::total_cmp);
        let hits = |v: &[f64]| feed(&mut History::new(), 30, DT, |i| vec![holds("a", v[i], 1)]);
        assert!(hits(&zigzag).is_empty());
        assert_eq!(hits(&sorted), [30]);
    }

    #[test]
    fn leak_stops_after_loading() {
        // Just opened: loads 20 MiB per sample for 30 samples, then flat. While still loading there is no telling.
        let hits = feed(&mut History::new(), 240, DT, |i| vec![holds("a", 500.0 + 20.0 * i.min(30) as f64, 1)]);
        // Stops reporting once the flat part is about 3 minutes long (r² drops below 0.9) and does not report again.
        assert_eq!(hits, (30..=48).collect::<Vec<_>>());
    }

    #[test]
    fn leak_absent_and_gap() {
        let grow = |i: usize| holds("a", 1024.0 + 4.0 * i as f64, 1);
        let mut h = History::new();
        feed(&mut h, 40, DT, |i| vec![grow(i)]);
        assert!(h.leak().is_some());
        // Absent for 5 samples: the series stays (padded with the last value) but an app that is not present is not
        // reported.
        assert!(feed(&mut h, 5, DT, |_| vec![]).is_empty());
        assert_eq!(h.leak["a"].points.len(), 45);
        feed(&mut h, 1, DT, |_| vec![grow(45)]);
        assert_eq!(h.leak["a"].points.len(), 46);
        feed(&mut h, 6, DT, |_| vec![]);
        assert!(h.leak.is_empty());

        let mut h = History::new();
        feed(&mut h, 40, DT, |i| vec![grow(i)]);
        h.push(Snapshot { seq: 401, dt: 600.0, gap: true, ..Snapshot::default() });
        assert!(h.leak().is_none() && h.leak.is_empty() && h.times.is_empty());
        assert_eq!(feed(&mut h, 30, DT, |i| vec![grow(i)]), [30]);
        assert_eq!(h.leak().unwrap().window_s, 290.0);
    }

    #[test]
    fn leak_eta() {
        const G: u64 = 1 << 30;
        // 300 snapshots; avail changes by `step` bytes per second from 10 GiB, free swap fixed at 1 GiB.
        let run = |step: i64| {
            let mut h = History::new();
            for seq in 1..=300u64 {
                let i = seq.div_ceil(LEAK_EVERY);
                let apps: Arc<[App]> = vec![holds("a", 1024.0 + 4.0 * i as f64, 1)].into();
                let mut s = Snapshot { seq, dt: 1.0, apps, ..Snapshot::default() };
                s.sys.mem.avail = (10 * G).saturating_add_signed(step * seq as i64);
                (s.sys.mem.swap_total, s.sys.mem.swap_used) = (3 * G, 2 * G);
                h.push(s);
            }
            h.leak().expect("leak").eta_s
        };
        // 11 GiB − 300 MiB = 10964 MiB left, falling 1 MiB/s.
        let eta = run(-(M as i64)).unwrap();
        assert!((eta - 10964.0).abs() < 1.0, "{eta}");
        assert_eq!(run(M as i64), None);
        assert_eq!(run(0), None);
        assert_eq!(run(-1024), None); // more than 24 hours
    }

    #[test]
    #[ignore = "timing, run with --release --ignored"]
    fn leak_cost() {
        // The most expensive case: all 250 apps grow steadily, so all of them go through every filter step.
        let apps = |i: usize| (0..250).map(|a| holds(&format!("a{a}"), 1024.0 + (4 * i + a % 7) as f64, 1)).collect();
        let mut h = History::new();
        feed(&mut h, LEAK_CAP, DT, apps);
        let s = h.live.clone().unwrap();
        let at = Instant::now();
        for _ in 0..200 {
            h.sample(std::hint::black_box(&s));
        }
        println!("one leak sample, 250 apps: {:?}", at.elapsed() / 200);
    }
}
