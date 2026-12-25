//! Diagnosis rules. Contract: docs/PLAN.md section 6.

use crate::history::Leak;
use crate::i18n::{Arg, Msg, key};
use crate::model::{App, AppKind, Cause, LINUX, Level, Snapshot, Str, Verdict};

const MIB: f32 = 1048576.0;

/// Negative, NaN and infinite become NaN: every threshold comparison with NaN is false, so no rule fires.
fn clean(v: f32) -> f32 {
    if v.is_finite() && v >= 0.0 { v } else { f32::NAN }
}

/// For adding and ranking: a bad number counts as none.
fn zero(v: f32) -> f64 {
    f64::from(clean(v).max(0.0))
}

#[derive(Clone, Copy)]
enum By {
    Mem,
    Cpu,
    Io,
    Gpu,
}

impl By {
    fn of(self, a: &App) -> f64 {
        match self {
            By::Mem => a.mem.saturating_add(a.swap) as f64,
            By::Cpu => zero(a.cpu),
            By::Io => zero(a.io_r) + zero(a.io_w),
            By::Gpu => zero(a.gpu),
        }
    }

    fn arg(self, v: f64) -> Arg {
        match self {
            By::Mem => Arg::Bytes(v as u64),
            By::Cpu => Arg::Num(v / 100.0, 1),
            By::Io => Arg::Rate(v as f32),
            By::Gpu => Arg::Pct(v as f32),
        }
    }

    /// (sentence for one app, sentence for two apps)
    fn keys(self) -> (&'static str, &'static str) {
        match self {
            By::Mem => (key("Holding the most: {a} {x}."), key("Holding the most: {a} {x}, {b} {y}.")),
            By::Cpu => (key("Using the most: {a} {n} cores."), key("Using the most: {a} {n} cores, {b} {m} cores.")),
            By::Io => {
                (key("Reading and writing the most: {a} {x}."), key("Reading and writing the most: {a} {x}, {b} {y}."))
            }
            By::Gpu => (key("Using the GPU the most: {a} {x}."), key("Using the GPU the most: {a} {x}, {b} {y}.")),
        }
    }
}

fn name(a: &App) -> Arg {
    Arg::App(a.key.clone(), a.name.clone())
}

/// The "most" clause: at most two apps, each with at least 15% of the total. Returns the leading app.
fn most<'a>(s: &'a Snapshot, by: By, out: &mut Vec<Msg>) -> Option<&'a App> {
    let mut total = 0.0;
    let mut top: [Option<(&App, f64)>; 2] = [None, None];
    for a in s.apps.iter() {
        let v = by.of(a);
        total += v;
        if v > top[0].map_or(0.0, |t| t.1) {
            top = [Some((a, v)), top[0]];
        } else if v > top[1].map_or(0.0, |t| t.1) {
            top[1] = Some((a, v));
        }
    }
    let [first, second] = top.map(|t| t.filter(|t| t.1 >= total * 0.15));
    let (a, v) = first?;
    let (one, two) = by.keys();
    let (x, y) = if matches!(by, By::Cpu) { ("n", "m") } else { ("x", "y") };
    let msg = Msg::new(if second.is_some() { two } else { one }).with("a", name(a)).with(x, by.arg(v));
    out.push(match second {
        Some((b, w)) => msg.with("b", name(b)).with(y, by.arg(w)),
        None => msg,
    });
    Some(a)
}

/// The "waiting the longest" clause. `kind`: index into `App.psi` (cpu, memory, io).
fn waiting(s: &Snapshot, kind: usize, out: &mut Vec<Msg>) {
    if !s.sys.psi.ok {
        return;
    }
    let mut best: Option<(&App, f32)> = None;
    for a in s.apps.iter() {
        let p = a.psi.get(kind).map_or(f32::NAN, |&p| clean(p));
        let outside = a.kind == AppKind::Kernel || matches!(&*a.key, "kernel" | "other");
        if !outside && p >= 5.0 && best.is_none_or(|b| p > b.1) {
            best = Some((a, p));
        }
    }
    if let Some((a, p)) = best {
        out.push(Msg::new("Waiting the longest: {a} ({p}).").with("a", name(a)).with("p", Arg::Pct(p)));
    }
}

fn verdict(level: Level, cause: Cause, line: Msg, detail: Vec<Msg>, focus: Option<&App>) -> Verdict {
    Verdict { level, cause, line, detail, focus: focus.map(|a| a.key.clone()) }
}

pub fn diagnose(s: &Snapshot, leak: Option<&Leak>) -> Verdict {
    if s.seq < 3 {
        return verdict(Level::Note, Cause::Warmup, Msg::new("Sampling."), Vec::new(), None);
    }
    let mut v = rules(s, leak.filter(|l| l.rate.is_finite() && l.rate > 0.0));
    if LINUX && !s.sys.psi.ok {
        v.detail.push(Msg::new(
            "This machine doesn't allow reading PSI, so there's no telling which programs are waiting.",
        ));
    }
    v
}

fn rules(s: &Snapshot, leak: Option<&Leak>) -> Verdict {
    let (cpu, mem, psi) = (&s.sys.cpu, &s.sys.mem, &s.sys.psi);
    let mut d = Vec::new();
    let per_min = |l: &Leak| Arg::Bytes((l.rate * 60.0) as u64);
    let total = clean(cpu.total);
    // When PSI cannot be read every PSI number is NaN: the rules that rely on them turn themselves off.
    let p = |v: f32| if psi.ok { clean(v) } else { f32::NAN };
    let cpu_wait = p(psi.cpu.some10);
    // "No program is waiting (yet)" may only be said when the numbers allow it.
    let calm = psi.ok && cpu_wait < 20.0;

    // Rules 1 and 2.
    let (mem_some, mem_full) = (p(psi.mem.some10), p(psi.mem.full10));
    let memory = if mem.oom_60s > 0 {
        let line = if mem.oom_60s == 1 {
            Msg::new("Out of memory: the kernel killed a process in the last minute.")
        } else {
            Msg::new("Out of memory: the kernel killed {n} processes in the last minute.")
                .with("n", Arg::Count(mem.oom_60s.into()))
        };
        Some((Level::Crit, Cause::Oom, line))
    } else if mem_full >= 5.0 || mem_some >= 5.0 {
        let level = if mem_full >= 5.0 || mem_some >= 20.0 { Level::Crit } else { Level::Warn };
        let line = Msg::new("Low on memory: programs spend {p} of their time waiting for it.");
        Some((level, Cause::Memory, line.with("p", Arg::Pct(mem_some))))
    } else if !psi.ok && mem.avail < mem.total / 20 {
        let line = Msg::new("Almost out of memory: {x} still free.").with("x", Arg::Bytes(mem.avail));
        Some((Level::Warn, Cause::Memory, line))
    } else {
        None
    };
    if let Some((level, cause, line)) = memory {
        let top = most(s, By::Mem, &mut d);
        if cause == Cause::Memory
            && let (Some(a), Some(l)) = (top, leak)
            && a.key == l.app
        {
            d.push(Msg::new("{a} is growing {rate}/min.").with("a", name(a)).with("rate", per_min(l)));
        }
        waiting(s, 1, &mut d);
        if cause == Cause::Memory {
            let free = Msg::new("{avail} of RAM free, {used} of swap used.");
            d.push(free.with("avail", Arg::Bytes(mem.avail)).with("used", Arg::Bytes(mem.swap_used)));
        }
        return verdict(level, cause, line, d, top);
    }

    // Rule 3. A laptop hitting the thermal limit with only one busy core is common, and the machine loses nothing much
    // then. So thermal throttling is checked before disk and CPU only when the machine is heavily loaded. Otherwise it
    // is checked after them, so it does not hide the real cause.
    let held = clean(cpu.throttle_ms);
    let loaded = total >= 50.0;
    let thermal = |level| {
        let mut d = Vec::new();
        let ms = Arg::Count(held.round() as u64);
        let line = match cpu.pkg_temp.map(clean).filter(|t| !t.is_nan()) {
            Some(t) => Msg::new("CPU is throttling from heat: {t}°C, held back {ms} ms every second.")
                .with("t", Arg::Count(t.round() as u64)),
            None => Msg::new("CPU is throttling from heat: held back {ms} ms every second."),
        };
        let top = most(s, By::Cpu, &mut d);
        waiting(s, 0, &mut d);
        verdict(level, Cause::Thermal, line.with("ms", ms), d, top)
    };
    if held >= 400.0 && loaded {
        return thermal(Level::Crit);
    }

    // Rule 4.
    let (io_some, io_full) = (p(psi.io.some10), p(psi.io.full10));
    if io_full >= 10.0 || io_some >= 10.0 {
        let level = if io_full >= 10.0 || io_some >= 25.0 { Level::Crit } else { Level::Warn };
        let line = Msg::new("Disk is the bottleneck: programs spend {p} of their time waiting for I/O.");
        // Only swap on a real disk counts, and it is mentioned only when it really is most of it: swap into zram does
        // not touch the disk.
        let swap = zero(mem.swap_disk);
        let (read, write) = s.sys.disk_io();
        if swap >= f64::from(20.0 * MIB) && swap > (zero(read) + zero(write)) / 2.0 {
            let msg = Msg::new("Most of it is swap ({x}); the root cause is still a lack of RAM.");
            d.push(msg.with("x", Arg::Rate(swap as f32)));
        }
        let cov = &s.sys.cov;
        let top = if cov.io_bytes >= 0.5 {
            most(s, By::Io, &mut d)
        } else {
            let msg = Msg::new(
                "Can't point to a program yet: only {p} of reads and writes can be traced to apps ({r}/{n} processes let their numbers be read).",
            );
            d.push(
                msg.with("p", Arg::Pct(cov.io_bytes * 100.0))
                    .with("r", Arg::Count(cov.io_procs.0.into()))
                    .with("n", Arg::Count(cov.io_procs.1.into())),
            );
            None
        };
        waiting(s, 2, &mut d);
        let busiest = s.sys.disks.iter().filter(|x| !clean(x.busy).is_nan()).max_by(|a, b| a.busy.total_cmp(&b.busy));
        if let Some(disk) = busiest {
            let msg = Msg::new("Disk {d} is {p} busy.").with("d", Arg::Text(disk.name.clone()));
            d.push(msg.with("p", Arg::Pct(disk.busy)));
        }
        return verdict(level, Cause::Io, line.with("p", Arg::Pct(io_some)), d, top);
    }

    // Rule 5.
    let cpu_full = if psi.ok {
        (cpu_wait >= 20.0 && total >= 85.0).then(|| {
            let level = if cpu_wait >= 50.0 { Level::Crit } else { Level::Warn };
            let line = Msg::new("CPU is overloaded: programs spend {p} of their time waiting for a turn.");
            (level, line.with("p", Arg::Pct(cpu_wait)))
        })
    } else {
        (total >= 95.0).then(|| (Level::Warn, Msg::new("The CPU is running flat out.")))
    };
    if let Some((level, line)) = cpu_full {
        let top = most(s, By::Cpu, &mut d);
        waiting(s, 0, &mut d);
        return verdict(level, Cause::Cpu, line, d, top);
    }

    // The rest of rule 3.
    if held >= 100.0 {
        return thermal(if loaded { Level::Warn } else { Level::Note });
    }

    // Rule 1b: a cgroup hit its own RAM limit. The machine is not out of RAM, but a program has just really died.
    if mem.oom_limit_60s > 0 {
        let line = if mem.oom_limit_60s == 1 {
            Msg::new("The kernel killed a process that hit its own memory limit in the last minute.")
        } else {
            Msg::new("The kernel killed {n} processes that hit their own memory limit in the last minute.")
                .with("n", Arg::Count(mem.oom_limit_60s.into()))
        };
        d.push(Msg::new("The machine itself has {avail} of RAM free.").with("avail", Arg::Bytes(mem.avail)));
        return verdict(Level::Note, Cause::Oom, line, d, None);
    }

    // Rule 6: the most throttled app.
    let mut hit: Option<&App> = None;
    for a in s.apps.iter() {
        if clean(a.throttled) >= 10.0 && hit.is_none_or(|h| a.throttled > h.throttled) {
            hit = Some(a);
        }
    }
    if let Some(a) = hit {
        // A limit set on a parent cgroup leaves the app without a quota of its own.
        let line = match a.quota.map(clean).filter(|q| !q.is_nan()) {
            Some(q) => Msg::new("{a} is hitting its {q} CPU limit: held back {p} of the time.").with("q", Arg::Pct(q)),
            None => Msg::new("{a} is hitting a CPU limit: held back {p} of the time."),
        };
        waiting(s, 0, &mut d);
        let line = line.with("a", name(a)).with("p", Arg::Pct(a.throttled));
        return verdict(Level::Note, Cause::Quota, line, d, Some(a));
    }

    // Rule 7. From 60% up, waiting is understandable (two threads sharing one core), nothing unusual.
    if cpu_wait >= 20.0 && total < 85.0 {
        let top = most(s, By::Cpu, &mut d);
        waiting(s, 0, &mut d);
        let line = if total < 60.0 {
            d.push(Msg::new("The numbers at hand don't show why."));
            Msg::new("Something is waiting for CPU even though {x} of it is idle.").with("x", Arg::Pct(100.0 - total))
        } else {
            Msg::new("CPU is busy: programs spend {p} of their time waiting for a turn.").with("p", Arg::Pct(cpu_wait))
        };
        return verdict(Level::Note, Cause::Cpu, line, d, top);
    }

    // Rule 8.
    let out = clean(mem.swap_out);
    if out >= 10.0 * MIB {
        let line = if calm {
            Msg::new("Swapping out {x}, though nothing is waiting yet.")
        } else {
            Msg::new("Swapping out {x}.")
        };
        return verdict(Level::Note, Cause::Swap, line.with("x", Arg::Rate(out)), d, None);
    }

    // Rule 9: the busiest card.
    let gpu = s.sys.gpus.iter().filter(|g| clean(g.util) >= 95.0).max_by(|a, b| a.util.total_cmp(&b.util));
    if let Some(g) = gpu {
        let line = match g.temp.map(clean).filter(|t| !t.is_nan()) {
            Some(t) => Msg::new("{gpu} is at {util}, {temp}°C.").with("temp", Arg::Count(t.round() as u64)),
            None => Msg::new("{gpu} is at {util}."),
        };
        let top = most(s, By::Gpu, &mut d);
        let line = line.with("gpu", Arg::Text(g.name.clone())).with("util", Arg::Pct(g.util));
        return verdict(Level::Note, Cause::Gpu, line, d, top);
    }

    // Rule 10.
    let irq = p(psi.irq_full10);
    if irq >= 5.0 {
        let line = Msg::new("The kernel spends {x} of its time handling interrupts.").with("x", Arg::Pct(irq));
        d.push(Msg::new("It can't be attributed to any program."));
        return verdict(Level::Note, Cause::Irq, line, d, None);
    }

    // Rule 11.
    if let Some(l) = leak {
        let line = Msg::new("{a} may be leaking memory: growing {rate}/min steadily for {window}.")
            .with("a", Arg::App(l.app.clone(), l.name.clone()))
            .with("rate", per_min(l))
            .with("window", Arg::Dur(l.window_s.into()));
        if let Some(eta) = l.eta_s.map(clean).filter(|e| !e.is_nan()) {
            let msg = Msg::new("At this rate RAM and swap run out in about {dur} (at {clock}).");
            let at = s.wall.saturating_add(eta as i64);
            d.push(msg.with("dur", Arg::Dur(eta.into())).with("clock", Arg::Clock(at)));
        }
        let focus: Option<Str> = Some(l.app.clone());
        return Verdict { focus, ..verdict(Level::Note, Cause::Leak, line, d, None) };
    }

    // Rule 12.
    let msg = if calm {
        Msg::new("CPU {total}, {avail} of RAM free, nothing is waiting.")
    } else {
        Msg::new("CPU {total}, {avail} of RAM free.")
    };
    d.push(msg.with("total", Arg::Pct(cpu.total)).with("avail", Arg::Bytes(mem.avail)));
    verdict(Level::Ok, Cause::Fine, Msg::new("Running fine."), d, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n;
    use crate::model::{Disk, Gpu};
    use crate::theme;

    const G: u64 = 1 << 30;

    fn app(key: &str) -> App {
        App { key: key.into(), name: key.to_uppercase().into(), psi: [-1.0; 3], ..App::default() }
    }

    /// A healthy machine: no rule fires.
    fn snap() -> Snapshot {
        let mut s = Snapshot { seq: 10, wall: 1_000_000, ..Snapshot::default() };
        s.sys.psi.ok = true;
        s.sys.cpu.total = 12.0;
        (s.sys.mem.total, s.sys.mem.avail) = (32 * G, 20 * G);
        s.sys.cov.io_bytes = 1.0;
        s
    }

    fn with_apps(mut s: Snapshot, apps: Vec<App>) -> Snapshot {
        s.apps = apps.into();
        s
    }

    fn leak() -> Leak {
        Leak { app: "a".into(), name: "A".into(), rate: MIB, window_s: 600.0, eta_s: None }
    }

    fn texts(v: &Verdict) -> Vec<String> {
        std::iter::once(&v.line).chain(&v.detail).map(Msg::to_string).collect()
    }

    /// Compares the main line and then each clause word for word, in both languages.
    #[track_caller]
    fn check(v: &Verdict, level: Level, cause: Cause, focus: Option<&str>, en: &[&str], vi: &[&str]) {
        assert_eq!((v.level, v.cause, v.focus.as_deref()), (level, cause, focus), "{:?}", texts(v));
        assert_eq!(texts(v), en);
        assert!(i18n::set("vi"));
        let got = texts(v);
        i18n::set("en");
        assert_eq!(got, vi);
    }

    fn cause(s: &Snapshot) -> Cause {
        diagnose(s, None).cause
    }

    #[cfg(target_os = "linux")]
    const NO_PSI_EN: &str = "This machine doesn't allow reading PSI, so there's no telling which programs are waiting.";
    #[cfg(target_os = "linux")]
    const NO_PSI_VI: &str = "Máy này không cho đọc PSI nên không biết chương trình nào đang phải chờ.";

    #[test]
    fn warmup() {
        let mut s = snap();
        s.sys.mem.oom_60s = 1;
        s.seq = 2;
        check(&diagnose(&s, None), Level::Note, Cause::Warmup, None, &["Sampling."], &["Đang lấy mẫu."]);
        s.seq = 3;
        assert_eq!(cause(&s), Cause::Oom);
    }

    /// A container hits its own RAM limit: with RAM to spare, the whole machine must not be reported red.
    #[test]
    fn cgroup_limit_is_not_out_of_memory() {
        let mut s = with_apps(snap(), hungry());
        s.sys.mem.avail = 32 * G;
        s.sys.mem.oom_limit_60s = 2;
        check(
            &diagnose(&s, None),
            Level::Note,
            Cause::Oom,
            None,
            &[
                "The kernel killed 2 processes that hit their own memory limit in the last minute.",
                "The machine itself has 32.0 GiB of RAM free.",
            ],
            &[
                "Trong một phút qua, nhân đã diệt 2 tiến trình vì chạm trần RAM riêng của chúng.",
                "Cả máy vẫn còn trống 32,0 GiB RAM.",
            ],
        );
        s.sys.mem.oom_60s = 1;
        assert_eq!(diagnose(&s, None).level, Level::Crit);
    }

    fn hungry() -> Vec<App> {
        vec![
            App { mem: 16 * G, swap: 2 * G, psi: [0.0, 4.9, 0.0], ..app("a") },
            App { mem: 6 * G, psi: [0.0, 31.0, 0.0], ..app("b") },
            App { mem: G, ..app("c") },
            App { psi: [0.0, 99.0, 0.0], kind: AppKind::Kernel, ..app("kernel") },
            App { psi: [0.0, 98.0, 0.0], ..app("other") },
        ]
    }

    #[test]
    fn oom() {
        let mut s = with_apps(snap(), hungry());
        s.sys.mem.oom_60s = 3;
        check(
            &diagnose(&s, Some(&leak())),
            Level::Crit,
            Cause::Oom,
            Some("a"),
            &[
                "Out of memory: the kernel killed 3 processes in the last minute.",
                "Holding the most: A 18.0 GiB, B 6.0 GiB.",
                "Waiting the longest: B (31%).",
            ],
            &[
                "Máy vừa hết RAM: nhân đã diệt 3 tiến trình trong một phút qua.",
                "Giữ nhiều nhất: A 18,0 GiB, B 6,0 GiB.",
                "Chờ lâu nhất: B (31%).",
            ],
        );
        s.sys.mem.oom_60s = 1;
        s.apps = Vec::new().into();
        check(
            &diagnose(&s, None),
            Level::Crit,
            Cause::Oom,
            None,
            &["Out of memory: the kernel killed a process in the last minute."],
            &["Máy vừa hết RAM: nhân đã diệt 1 tiến trình trong một phút qua."],
        );
    }

    #[test]
    fn memory() {
        let mut s = with_apps(snap(), hungry());
        s.sys.psi.mem.some10 = 12.0;
        s.sys.mem.avail = G;
        s.sys.mem.swap_used = 2 * G;
        // The leak is in the same app as the leader.
        check(
            &diagnose(&s, Some(&leak())),
            Level::Warn,
            Cause::Memory,
            Some("a"),
            &[
                "Low on memory: programs spend 12% of their time waiting for it.",
                "Holding the most: A 18.0 GiB, B 6.0 GiB.",
                "A is growing 60.0 MiB/min.",
                "Waiting the longest: B (31%).",
                "1.0 GiB of RAM free, 2.0 GiB of swap used.",
            ],
            &[
                "Máy chậm vì thiếu RAM: các chương trình mất 12% thời gian chờ bộ nhớ.",
                "Giữ nhiều nhất: A 18,0 GiB, B 6,0 GiB.",
                "A đang tăng 60,0 MiB/phút.",
                "Chờ lâu nhất: B (31%).",
                "RAM còn trống 1,0 GiB, swap đã dùng 2,0 GiB.",
            ],
        );
        let other = Leak { app: "b".into(), ..leak() };
        assert_eq!(diagnose(&s, Some(&other)).detail.len(), 3);

        for (some, full, want) in [
            (5.0, 0.0, Some(Level::Warn)),
            (4.9, 0.0, None),
            (19.9, 4.9, Some(Level::Warn)),
            (20.0, 0.0, Some(Level::Crit)),
            (6.0, 5.0, Some(Level::Crit)),
        ] {
            (s.sys.psi.mem.some10, s.sys.psi.mem.full10) = (some, full);
            let v = diagnose(&s, None);
            assert_eq!((v.cause == Cause::Memory).then_some(v.level), want, "{some} {full}");
        }
    }

    #[test]
    fn fifteen_percent() {
        let mut s = snap();
        s.sys.psi.mem.some10 = 5.0;
        let apps = |first: u64| {
            let mut v = vec![App { mem: first, ..app("a") }];
            v.extend((0..17).map(|i| App { mem: (100 - first) / 17, ..app(&format!("z{i}")) }));
            v
        };
        s = with_apps(s, apps(15));
        assert_eq!(diagnose(&s, None).focus.as_deref(), Some("a"));
        s = with_apps(s, apps(14));
        s.apps = s
            .apps
            .iter()
            .cloned()
            .map(|mut a| {
                if &*a.key == "z0" {
                    a.mem += 1;
                }
                a
            })
            .collect();
        // Total 100, no app reaches 15%: the whole clause is dropped.
        let v = diagnose(&s, None);
        assert_eq!((v.focus, v.detail.len()), (None, 1));
    }

    fn busy_apps() -> Vec<App> {
        vec![
            App { cpu: 1420.0, psi: [12.0, 0.0, 0.0], ..app("a") },
            App { cpu: 100.0, psi: [40.0, 0.0, 0.0], ..app("b") },
        ]
    }

    #[test]
    fn thermal() {
        let mut s = with_apps(snap(), busy_apps());
        s.sys.cpu.total = 50.0;
        s.sys.cpu.throttle_ms = 520.0;
        s.sys.cpu.pkg_temp = Some(97.0);
        let tail_en = ["Using the most: A 14.2 cores.", "Waiting the longest: B (40%)."];
        let tail_vi = ["Dùng nhiều nhất: A 14,2 lõi.", "Chờ lâu nhất: B (40%)."];
        check(
            &diagnose(&s, None),
            Level::Crit,
            Cause::Thermal,
            Some("a"),
            &["CPU is throttling from heat: 97°C, held back 520 ms every second.", tail_en[0], tail_en[1]],
            &["CPU đang bị hãm vì nóng: 97°C, bị hãm 520 ms mỗi giây.", tail_vi[0], tail_vi[1]],
        );
        s.sys.cpu.pkg_temp = None;
        s.sys.cpu.throttle_ms = 100.0;
        check(
            &diagnose(&s, None),
            Level::Warn,
            Cause::Thermal,
            Some("a"),
            &["CPU is throttling from heat: held back 100 ms every second.", tail_en[0], tail_en[1]],
            &["CPU đang bị hãm vì nóng: bị hãm 100 ms mỗi giây.", tail_vi[0], tail_vi[1]],
        );
        for (ms, want) in [(99.9, None), (399.0, Some(Level::Warn)), (400.0, Some(Level::Crit))] {
            s.sys.cpu.throttle_ms = ms;
            let v = diagnose(&s, None);
            assert_eq!((v.cause == Cause::Thermal).then_some(v.level), want, "{ms}");
        }
        // Light load but hot: only a note, and it gives way to disk. Under heavy load, hard throttling beats disk,
        // light throttling still gives way.
        for (total, ms, io, want) in [
            (49.9, 520.0, 0.0, (Level::Note, Cause::Thermal)),
            (49.9, 520.0, 30.0, (Level::Crit, Cause::Io)),
            (50.0, 520.0, 30.0, (Level::Crit, Cause::Thermal)),
            (50.0, 399.0, 30.0, (Level::Crit, Cause::Io)),
        ] {
            (s.sys.cpu.total, s.sys.cpu.throttle_ms, s.sys.psi.io.some10) = (total, ms, io);
            let v = diagnose(&s, None);
            assert_eq!((v.level, v.cause), want, "{total} {ms} {io}");
        }
    }

    fn disk_snap() -> Snapshot {
        let apps = vec![
            App { io_r: 30.0 * MIB, io_w: 10.0 * MIB, psi: [0.0, 0.0, 22.0], ..app("a") },
            App { io_w: 20.0 * MIB, ..app("b") },
        ];
        let mut s = with_apps(snap(), apps);
        s.sys.psi.io.some10 = 18.0;
        s.sys.disks = vec![
            Disk { name: "sda".into(), busy: 3.0, ..Disk::default() },
            Disk { name: "nvme0n1".into(), busy: 96.0, ..Disk::default() },
            Disk { name: "sdb".into(), busy: f32::NAN, ..Disk::default() },
        ];
        s
    }

    #[test]
    fn io() {
        let mut s = disk_snap();
        check(
            &diagnose(&s, None),
            Level::Warn,
            Cause::Io,
            Some("a"),
            &[
                "Disk is the bottleneck: programs spend 18% of their time waiting for I/O.",
                "Reading and writing the most: A 40.0 MiB/s, B 20.0 MiB/s.",
                "Waiting the longest: A (22%).",
                "Disk nvme0n1 is 96% busy.",
            ],
            &[
                "Máy chậm vì đĩa: các chương trình mất 18% thời gian chờ đọc ghi.",
                "Đọc ghi nhiều nhất: A 40,0 MiB/s, B 20,0 MiB/s.",
                "Chờ lâu nhất: A (22%).",
                "Đĩa nvme0n1 bận 96%.",
            ],
        );
        // Swap is the root, and not enough can be attributed to apps.
        s.sys.mem.swap_disk = 20.0 * MIB;
        (s.sys.disks[0].read, s.sys.disks[0].write) = (25.0 * MIB, 14.0 * MIB);
        s.sys.cov.io_bytes = 0.31;
        s.sys.cov.io_procs = (210, 1272);
        check(
            &diagnose(&s, None),
            Level::Warn,
            Cause::Io,
            None,
            &[
                "Disk is the bottleneck: programs spend 18% of their time waiting for I/O.",
                "Most of it is swap (20.0 MiB/s); the root cause is still a lack of RAM.",
                "Can't point to a program yet: only 31% of reads and writes can be traced to apps (210/1,272 processes let their numbers be read).",
                "Waiting the longest: A (22%).",
                "Disk nvme0n1 is 96% busy.",
            ],
            &[
                "Máy chậm vì đĩa: các chương trình mất 18% thời gian chờ đọc ghi.",
                "Phần lớn là do swap (20,0 MiB/s), gốc vẫn là thiếu RAM.",
                "Chưa chỉ ra được chương trình nào: chỉ quy được 31% lượng đọc ghi cho app (210/1.272 tiến trình cho đọc số liệu).",
                "Chờ lâu nhất: A (22%).",
                "Đĩa nvme0n1 bận 96%.",
            ],
        );
        s.sys.cov.io_bytes = 0.5;
        assert_eq!(diagnose(&s, None).detail.len(), 4);
        // The disk is busy with something else and swap is only part of it: swap must not get the blame.
        s.sys.disks[0].read = 2000.0 * MIB;
        let v = diagnose(&s, None);
        assert_eq!((v.detail.len(), v.focus.as_deref()), (3, Some("a")));
        // A lot of swap, but it is in zram.
        s.sys.disks[0].read = 0.0;
        (s.sys.mem.swap_in, s.sys.mem.swap_out, s.sys.mem.swap_disk) = (300.0 * MIB, 90.0 * MIB, 19.9 * MIB);
        assert_eq!(diagnose(&s, None).detail.len(), 3);
        for (some, full, want) in [
            (9.9, 9.9, None),
            (10.0, 0.0, Some(Level::Warn)),
            (24.9, 0.0, Some(Level::Warn)),
            (25.0, 0.0, Some(Level::Crit)),
            (0.0, 10.0, Some(Level::Crit)),
        ] {
            (s.sys.psi.io.some10, s.sys.psi.io.full10) = (some, full);
            let v = diagnose(&s, None);
            assert_eq!((v.cause == Cause::Io).then_some(v.level), want, "{some} {full}");
        }
    }

    fn cpu_snap(wait: f32, total: f32) -> Snapshot {
        let mut s = with_apps(snap(), busy_apps());
        (s.sys.psi.cpu.some10, s.sys.cpu.total) = (wait, total);
        s
    }

    #[test]
    fn cpu_overloaded() {
        check(
            &diagnose(&cpu_snap(34.0, 97.0), None),
            Level::Warn,
            Cause::Cpu,
            Some("a"),
            &[
                "CPU is overloaded: programs spend 34% of their time waiting for a turn.",
                "Using the most: A 14.2 cores.",
                "Waiting the longest: B (40%).",
            ],
            &[
                "CPU quá tải: các chương trình mất 34% thời gian chờ đến lượt.",
                "Dùng nhiều nhất: A 14,2 lõi.",
                "Chờ lâu nhất: B (40%).",
            ],
        );
        for (wait, total, want) in [
            (20.0, 85.0, Some(Level::Warn)),
            (49.9, 85.0, Some(Level::Warn)),
            (50.0, 85.0, Some(Level::Crit)),
            (19.9, 99.0, None),
            (50.0, 84.9, Some(Level::Note)),
        ] {
            let v = diagnose(&cpu_snap(wait, total), None);
            assert_eq!((v.cause == Cause::Cpu).then_some(v.level), want, "{wait} {total}");
        }
    }

    #[test]
    fn quota() {
        let apps = vec![
            App { throttled: 12.0, quota: Some(50.0), ..app("a") },
            App { throttled: 24.0, quota: Some(200.0), psi: [18.0, 0.0, 0.0], ..app("b") },
        ];
        let mut s = with_apps(snap(), apps);
        check(
            &diagnose(&s, None),
            Level::Note,
            Cause::Quota,
            Some("b"),
            &["B is hitting its 200% CPU limit: held back 24% of the time.", "Waiting the longest: B (18%)."],
            &["B đang bị kìm CPU ở 200%: bị hãm 24% thời gian.", "Chờ lâu nhất: B (18%)."],
        );
        s = with_apps(s, vec![App { throttled: 10.0, ..app("a") }]);
        check(
            &diagnose(&s, None),
            Level::Note,
            Cause::Quota,
            Some("a"),
            &["A is hitting a CPU limit: held back 10% of the time."],
            &["A đang bị kìm CPU: bị hãm 10% thời gian."],
        );
        s = with_apps(s, vec![App { throttled: 9.9, ..app("a") }]);
        assert_eq!(cause(&s), Cause::Fine);
    }

    #[test]
    fn waiting_with_idle_cpu() {
        check(
            &diagnose(&cpu_snap(20.0, 25.0), None),
            Level::Note,
            Cause::Cpu,
            Some("a"),
            &[
                "Something is waiting for CPU even though 75% of it is idle.",
                "Using the most: A 14.2 cores.",
                "Waiting the longest: B (40%).",
                "The numbers at hand don't show why.",
            ],
            &[
                "Có chương trình phải chờ CPU dù máy còn rảnh 75%.",
                "Dùng nhiều nhất: A 14,2 lõi.",
                "Chờ lâu nhất: B (40%).",
                "Số liệu hiện có không chỉ ra lý do.",
            ],
        );
        assert_eq!(cause(&cpu_snap(19.9, 25.0)), Cause::Fine);
        assert_eq!(cause(&cpu_snap(20.0, 59.9)), Cause::Cpu);
        // Between rule 5 and "the machine has room": busy but not overloaded yet.
        for total in [60.0, 84.9] {
            check(
                &diagnose(&cpu_snap(30.0, total), None),
                Level::Note,
                Cause::Cpu,
                Some("a"),
                &[
                    "CPU is busy: programs spend 30% of their time waiting for a turn.",
                    "Using the most: A 14.2 cores.",
                    "Waiting the longest: B (40%).",
                ],
                &[
                    "CPU đang bận: các chương trình mất 30% thời gian chờ đến lượt.",
                    "Dùng nhiều nhất: A 14,2 lõi.",
                    "Chờ lâu nhất: B (40%).",
                ],
            );
        }
    }

    #[test]
    #[cfg(target_os = "linux")] // only there the missing PSI is worth a sentence
    fn swap() {
        let mut s = snap();
        s.sys.mem.swap_out = 10.0 * MIB;
        check(
            &diagnose(&s, None),
            Level::Note,
            Cause::Swap,
            None,
            &["Swapping out 10.0 MiB/s, though nothing is waiting yet."],
            &["Máy đang đẩy 10,0 MiB/s ra swap dù chưa chương trình nào phải chờ."],
        );
        s.sys.psi.ok = false; // without knowing whether anyone is waiting, it must not say nobody is yet
        check(
            &diagnose(&s, None),
            Level::Note,
            Cause::Swap,
            None,
            &["Swapping out 10.0 MiB/s.", NO_PSI_EN],
            &["Máy đang đẩy 10,0 MiB/s ra swap.", NO_PSI_VI],
        );
        s.sys.mem.swap_out = 10.0 * MIB - 1.0;
        assert_eq!(cause(&s), Cause::Fine);
    }

    #[test]
    fn gpu() {
        let apps = vec![App { gpu: 70.0, ..app("a") }, App { gpu: 27.0, ..app("b") }];
        let mut s = with_apps(snap(), apps);
        let card = |name: &str, util, temp| Gpu { name: name.into(), util, temp, ..Gpu::default() };
        s.sys.gpus = vec![card("Intel", 10.0, None), card("RTX", 97.0, Some(71.0))];
        check(
            &diagnose(&s, None),
            Level::Note,
            Cause::Gpu,
            Some("a"),
            &["RTX is at 97%, 71°C.", "Using the GPU the most: A 70%, B 27%."],
            &["RTX đang chạy 97%, 71°C.", "Dùng GPU nhiều nhất: A 70%, B 27%."],
        );
        s = with_apps(s, vec![App { gpu: 95.0, ..app("a") }]);
        s.sys.gpus = vec![card("Intel", 95.0, None)];
        check(
            &diagnose(&s, None),
            Level::Note,
            Cause::Gpu,
            Some("a"),
            &["Intel is at 95%.", "Using the GPU the most: A 95%."],
            &["Intel đang chạy 95%.", "Dùng GPU nhiều nhất: A 95%."],
        );
        s.sys.gpus = vec![card("Intel", 94.9, None)];
        assert_eq!(cause(&s), Cause::Fine);
    }

    #[test]
    fn irq() {
        let mut s = snap();
        s.sys.psi.irq_full10 = 5.0;
        check(
            &diagnose(&s, None),
            Level::Note,
            Cause::Irq,
            None,
            &["The kernel spends 5.0% of its time handling interrupts.", "It can't be attributed to any program."],
            &["Nhân mất 5,0% thời gian xử lý ngắt.", "Không quy được cho chương trình nào."],
        );
        s.sys.psi.irq_full10 = 4.9;
        assert_eq!(cause(&s), Cause::Fine);
    }

    #[test]
    fn leaking() {
        let mut s = snap();
        let mut l = leak();
        let en = "A may be leaking memory: growing 60.0 MiB/min steadily for 10 min.";
        let vi = "A có dấu hiệu rò bộ nhớ: tăng đều 60,0 MiB/phút suốt 10 phút.";
        check(&diagnose(&s, Some(&l)), Level::Note, Cause::Leak, Some("a"), &[en], &[vi]);
        l.eta_s = Some(5400.0);
        let at = theme::clock(s.wall + 5400);
        check(
            &diagnose(&s, Some(&l)),
            Level::Note,
            Cause::Leak,
            Some("a"),
            &[en, &format!("At this rate RAM and swap run out in about 1 h 30 min (at {at}).")],
            &[vi, &format!("Với đà này RAM và swap hết sau khoảng 1 giờ 30 phút (lúc {at}).")],
        );
        for rate in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            assert_eq!(diagnose(&s, Some(&Leak { rate, ..leak() })).cause, Cause::Fine);
        }
        s.sys.psi.irq_full10 = 5.0;
        assert_eq!(diagnose(&s, Some(&l)).cause, Cause::Irq);
    }

    #[test]
    fn fine() {
        check(
            &diagnose(&snap(), None),
            Level::Ok,
            Cause::Fine,
            None,
            &["Running fine.", "CPU 12%, 20.0 GiB of RAM free, nothing is waiting."],
            &["Máy đang ổn.", "CPU 12%, RAM còn trống 20,0 GiB, không chương trình nào phải chờ."],
        );
    }

    /// Each step turns on the rule right above the one currently winning.
    #[test]
    fn upper_rule_wins() {
        let mut s = snap();
        let l = leak();
        let mut step = |f: &dyn Fn(&mut Snapshot), want: Cause| {
            f(&mut s);
            assert_eq!(diagnose(&s, Some(&l)).cause, want);
        };
        step(&|_| {}, Cause::Leak);
        step(&|s| s.sys.psi.irq_full10 = 9.0, Cause::Irq);
        step(&|s| s.sys.gpus = vec![Gpu { util: 99.0, ..Gpu::default() }], Cause::Gpu);
        step(&|s| s.sys.mem.swap_out = 50.0 * MIB, Cause::Swap);
        step(&|s| (s.sys.psi.cpu.some10, s.sys.cpu.total) = (60.0, 30.0), Cause::Cpu);
        step(&|s| s.apps = vec![App { throttled: 50.0, ..app("a") }].into(), Cause::Quota);
        step(&|s| s.sys.cpu.total = 99.0, Cause::Cpu);
        step(&|s| s.sys.psi.io.some10 = 30.0, Cause::Io);
        step(&|s| s.sys.cpu.throttle_ms = 500.0, Cause::Thermal);
        step(&|s| s.sys.psi.mem.some10 = 30.0, Cause::Memory);
        step(&|s| s.sys.mem.oom_60s = 1, Cause::Oom);
        step(&|s| s.seq = 1, Cause::Warmup);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn without_psi() {
        let mut s = with_apps(snap(), busy_apps());
        s.sys.psi.ok = false;
        // Leftover PSI numbers must not fire any rule.
        s.sys.psi.mem.some10 = 90.0;
        s.sys.psi.io.some10 = 90.0;
        s.sys.psi.cpu.some10 = 90.0;
        s.sys.psi.irq_full10 = 90.0;
        check(
            &diagnose(&s, None),
            Level::Ok,
            Cause::Fine,
            None,
            &["Running fine.", "CPU 12%, 20.0 GiB of RAM free.", NO_PSI_EN],
            &["Máy đang ổn.", "CPU 12%, RAM còn trống 20,0 GiB.", NO_PSI_VI],
        );
        s.sys.cpu.total = 95.0;
        check(
            &diagnose(&s, None),
            Level::Warn,
            Cause::Cpu,
            Some("a"),
            &["The CPU is running flat out.", "Using the most: A 14.2 cores.", NO_PSI_EN],
            &["CPU đang chạy hết công suất.", "Dùng nhiều nhất: A 14,2 lõi.", NO_PSI_VI],
        );
        s.sys.cpu.total = 94.9;
        assert_eq!(cause(&s), Cause::Fine);
        (s.sys.mem.total, s.sys.mem.avail) = (20 * G, G - 1);
        check(
            &diagnose(&s, None),
            Level::Warn,
            Cause::Memory,
            None,
            &["Almost out of memory: 1,024 MiB still free.", "1,024 MiB of RAM free, 0 of swap used.", NO_PSI_EN]
                .map(|t| t.replace("1,024 MiB", &theme::bytes(G - 1)))
                .each_ref()
                .map(String::as_str),
            &{
                i18n::set("vi");
                let x = theme::bytes(G - 1);
                i18n::set("en");
                [
                    format!("Máy sắp hết RAM: còn trống {x}."),
                    format!("RAM còn trống {x}, swap đã dùng 0."),
                    NO_PSI_VI.into(),
                ]
            }
            .each_ref()
            .map(String::as_str),
        );
        s.sys.mem.avail = G;
        assert_eq!(cause(&s), Cause::Fine);
    }

    #[test]
    fn one_and_two_apps_and_waiting_threshold() {
        let both = |s: &Snapshot, at: usize, en: &str, vi: &str| {
            let v = diagnose(s, None);
            assert_eq!(v.detail[at].to_string(), en);
            i18n::set("vi");
            let got = v.detail[at].to_string();
            i18n::set("en");
            assert_eq!(got, vi);
        };
        let mut s = with_apps(snap(), vec![App { mem: G, io_r: MIB, psi: [0.0, 5.0, 0.0], ..app("a") }]);
        s.sys.psi.mem.some10 = 5.0;
        both(&s, 0, "Holding the most: A 1.0 GiB.", "Giữ nhiều nhất: A 1,0 GiB.");
        both(&s, 1, "Waiting the longest: A (5.0%).", "Chờ lâu nhất: A (5,0%).");
        s = with_apps(s, vec![App { psi: [0.0, 4.9, 0.0], io_r: MIB, ..app("a") }]);
        // Only the free RAM clause is left.
        assert_eq!(diagnose(&s, None).detail.len(), 1);
        (s.sys.psi.mem.some10, s.sys.psi.io.some10) = (0.0, 10.0);
        both(&s, 0, "Reading and writing the most: A 1.0 MiB/s.", "Đọc ghi nhiều nhất: A 1,0 MiB/s.");

        let mut s = cpu_snap(34.0, 97.0);
        s = with_apps(s, vec![App { cpu: 300.0, ..app("a") }, App { cpu: 100.0, ..app("b") }]);
        both(&s, 0, "Using the most: A 3.0 cores, B 1.0 cores.", "Dùng nhiều nhất: A 3,0 lõi, B 1,0 lõi.");
    }

    #[test]
    fn empty_snapshot() {
        assert_eq!(cause(&Snapshot::default()), Cause::Warmup);
        let v = diagnose(&Snapshot { seq: 5, ..Snapshot::default() }, None);
        assert_eq!(v.cause, Cause::Fine);
    }

    #[test]
    fn no_blaming_words() {
        let code = include_str!("diagnose.rs").split("#[cfg(test)]").next().unwrap().to_lowercase();
        let po = include_str!("../lang/vi.po").to_lowercase();
        for word in ["gây ra", "làm chậm", "thủ phạm", "caused by", "culprit", "slowed down by", "to blame"] {
            assert!(
                !po.contains(word) && !code.lines().any(|l| !l.trim_start().starts_with("//") && l.contains(word)),
                "{word}"
            );
        }
    }

    #[test]
    fn random_numbers() {
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut seen = std::collections::HashSet::new();
        for _ in 0..10_000 {
            let mut f = || {
                let r = next();
                match r % 12 {
                    0 => f32::NAN,
                    1 => f32::INFINITY,
                    2 => f32::NEG_INFINITY,
                    3 => -((r >> 8) as u32 as f32),
                    4 => f32::MAX,
                    5 | 6 => ((r >> 8) % 100_000_000) as f32,
                    7 | 8 => 0.0,
                    _ => ((r >> 8) % 120) as f32,
                }
            };
            // Sparse, so the rules further down also get a turn.
            let mut s = Snapshot { seq: 10, wall: i64::MAX - 1, ..Snapshot::default() };
            s.sys.psi.ok = f() != 0.0;
            for p in [&mut s.sys.psi.cpu, &mut s.sys.psi.mem, &mut s.sys.psi.io] {
                p.some10 = f() / 4.0;
                p.full10 = f() / 8.0;
            }
            s.sys.psi.irq_full10 = f() / 16.0;
            s.sys.cpu.total = f();
            s.sys.cpu.throttle_ms = if f() > 50.0 { f() } else { 0.0 };
            s.sys.cpu.pkg_temp = Some(f());
            s.sys.mem.oom_60s = u32::from(f() > 110.0);
            (s.sys.mem.total, s.sys.mem.avail) = (u64::MAX, f() as u64);
            (s.sys.mem.swap_in, s.sys.mem.swap_out) = (f() * MIB / 4.0, f() * MIB / 4.0);
            s.sys.mem.swap_used = f() as u64;
            s.sys.cov.io_bytes = f() / 100.0;
            s.sys.cov.io_procs = (f() as u32, f() as u32);
            s.sys.disks = vec![Disk { busy: f(), ..Disk::default() }, Disk { busy: f(), ..Disk::default() }];
            s.sys.gpus = vec![Gpu { util: f(), temp: Some(f()), ..Gpu::default() }];
            let apps: Vec<App> = ["a", "kernel", "other"]
                .iter()
                .map(|k| App {
                    cpu: f(),
                    mem: if f() > 100.0 { u64::MAX } else { f() as u64 },
                    swap: f() as u64,
                    io_r: f(),
                    io_w: f(),
                    gpu: f(),
                    psi: [f(), f(), f()],
                    throttled: if f() > 100.0 { f() } else { 0.0 },
                    quota: Some(f()),
                    ..app(k)
                })
                .collect();
            s.apps = apps.into();
            let l = Leak { rate: f(), window_s: f(), eta_s: Some(f()), ..leak() };
            let v = diagnose(&s, Some(&l));
            seen.insert(format!("{:?}", v.cause));
            for lang in ["en", "vi"] {
                i18n::set(lang);
                for t in texts(&v) {
                    assert!(!["NaN", "inf", "{", "}"].iter().any(|b| t.contains(b)), "{t}");
                }
            }
            i18n::set("en");
        }
        assert_eq!(seen.len(), 11, "rules the fuzzing never reached: {seen:?}");
    }

    #[test]
    #[ignore = "timing, run with --release --ignored"]
    fn cost() {
        let apps = (0..250)
            .map(|i| App { cpu: i as f32, mem: i * G / 64, psi: [30.0, 30.0, 30.0], ..app(&format!("a{i}")) })
            .collect();
        let mut s = with_apps(snap(), apps);
        // Memory: both the most and the waiting longest clauses, plus the leak.
        s.sys.psi.mem.some10 = 30.0;
        let l = Leak { app: "a249".into(), ..leak() };
        let at = std::time::Instant::now();
        for _ in 0..10_000 {
            std::hint::black_box(diagnose(std::hint::black_box(&s), Some(&l)));
        }
        let each = at.elapsed() / 10_000;
        println!("one round, 250 apps: {each:?}");
        assert!(cfg!(debug_assertions) || each.as_micros() < 50, "{each:?}");
    }

    fn step(c: &mut crate::collect::Collector, h: &mut crate::history::History, at: std::time::Instant) -> Snapshot {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let wall = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs() as i64);
        let mut s = c.tick(at.elapsed().as_secs_f64(), wall);
        s.verdict = diagnose(&s, h.leak());
        h.push(s.clone());
        s
    }

    #[test]
    #[ignore = "reads the real machine"]
    fn live_machine() {
        let (mut c, mut h) = (crate::collect::Collector::new("/".as_ref()), crate::history::History::new());
        let at = std::time::Instant::now();
        for _ in 0..12 {
            let s = step(&mut c, &mut h, at);
            if !s.seq.is_multiple_of(4) {
                continue;
            }
            let (y, v) = (&s.sys, &s.verdict);
            println!(
                "seq {} cpu {:.1} avail {} swap_out {:.0} some10 cpu {} mem {} io {} irq {} gpu {:?} | {:?} {:?}",
                s.seq,
                y.cpu.total,
                theme::bytes(y.mem.avail),
                y.mem.swap_out,
                y.psi.cpu.some10,
                y.psi.mem.some10,
                y.psi.io.some10,
                y.psi.irq_full10,
                y.gpus.iter().map(|g| g.util).collect::<Vec<_>>(),
                v.cause,
                v.level,
            );
            for lang in ["en", "vi"] {
                i18n::set(lang);
                println!("  {}", texts(v).join(" "));
            }
            i18n::set("en");
        }
    }

    /// A temporary scope limited to 50% runs an empty loop. Drop cleans up everything, even when an assert fails.
    struct Spin {
        kid: std::process::Child,
        name: String,
    }

    impl Drop for Spin {
        fn drop(&mut self) {
            for verb in ["stop", "reset-failed"] {
                let _ = std::process::Command::new("systemctl")
                    .args(["--user", verb, "--", &self.name])
                    .stderr(std::process::Stdio::null())
                    .status();
            }
            let _ = self.kid.kill();
            let _ = self.kid.wait();
        }
    }

    #[test]
    #[ignore = "needs a systemd user session"]
    fn live_quota() {
        // sched_ext (say scx_bpfland) may not enforce cpu.max: nr_throttled stays at 0 and the rule never fires.
        let ext = std::fs::read_to_string("/sys/kernel/sched_ext/state").unwrap_or_default();
        if ext.trim() == "enabled" {
            return eprintln!("skipped: running sched_ext");
        }
        let stem = format!("mach-test-{}-quota", std::process::id());
        let kid = std::process::Command::new("systemd-run")
            .args(["--user", "--scope", "-q", "--unit", &stem, "-p", "CPUQuota=50%"])
            .args(["sh", "-c", "while :; do :; done"])
            .spawn()
            .expect("systemd-run");
        let spin = Spin { kid, name: format!("{stem}.scope") };
        let (mut c, mut h) = (crate::collect::Collector::new("/".as_ref()), crate::history::History::new());
        let at = std::time::Instant::now();
        let mut last = Vec::new();
        for _ in 0..25 {
            let mut s = step(&mut c, &mut h, at);
            println!("real: {}", texts(&s.verdict).join(" "));
            // A single loop is enough to heat a laptop until it throttles, and rule 3 ranks above rule 6.
            s.sys.cpu.throttle_ms = 0.0;
            s.verdict = diagnose(&s, h.leak());
            last = texts(&s.verdict);
            let ours = s.apps.iter().find(|a| a.units.iter().any(|u| *u.name == *spin.name));
            let Some(a) = ours.filter(|a| s.verdict.cause == Cause::Quota && s.verdict.focus.as_ref() == Some(&a.key))
            else {
                continue;
            };
            let shown = crate::apps::display_name(&a.key, &a.name);
            assert!(last[0].starts_with(&format!("{shown} is hitting its 50% CPU limit:")), "{last:?}");
            println!("{}", last.join(" "));
            i18n::set("vi");
            println!("{}", texts(&s.verdict).join(" "));
            i18n::set("en");
            return;
        }
        panic!("the Quota rule never fired, last sentence: {last:?}");
    }
}
