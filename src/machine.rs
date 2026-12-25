//! Machine tab: every hardware number of exactly one snapshot, laid out like a printed table.
//! A field that cannot be read shows "-" or its whole section is hidden. No made-up numbers.

use crate::history::History;
use crate::i18n::{key, tr, trf, trn};
use crate::model::{BatStatus, Core, CoreKind, LINUX, NetKind, PowerSrc, Snapshot, measured};
use crate::tables::{PER_POINT, POINTS, known, spark};
use crate::theme::{self, Face, Res, accent, caution, danger, hue, muted, panel, primary, rule};
use crate::ui::{galley, hline, put, vline};
use eframe::egui::{self, Align2, Color32, Rect, Ui, pos2, vec2};

const PAD: f32 = 16.0;
const GUTTER: f32 = 24.0;
const ROW: f32 = 24.0;
/// From this width the sections below the core grid form two columns, then three: the longer a row, the harder it is
/// to line up a name with its number.
const TWO_COLS: f32 = 640.0;
const THREE_COLS: f32 = 1200.0;
const NONE: &str = "-";

/// One column of the page: written top to bottom, `y` is the top edge of the next row.
struct Page<'a> {
    ui: &'a mut Ui,
    x: f32,
    y: f32,
    w: f32,
}

impl Page<'_> {
    fn right(&self) -> f32 {
        self.x + self.w
    }

    /// Text centered vertically at `y`; `align` says whether `x` is the left or the right edge.
    #[allow(clippy::too_many_arguments)]
    fn text(&mut self, x: f32, y: f32, align: Align2, s: &str, face: Face, size: f32, color: Color32, width: f32) {
        let text = galley(self.ui, s, face, size, color, width);
        put(self.ui, pos2(x, y), align, text);
    }

    fn fill(&self, x: f32, y: f32, w: f32, h: f32, color: Color32) {
        self.ui.painter().rect_filled(Rect::from_min_size(pos2(x, y), vec2(w, h)), 0.0, color);
    }

    /// Section header: the name, a note on the right, a rule in the resource's color.
    fn section(&mut self, title: &str, note: &str, ink: Color32) {
        self.y += 12.0;
        let title_w = galley(self.ui, title, Face::Strong, 15.0, primary(), self.w).size().x;
        self.text(self.x, self.y + 10.0, Align2::LEFT_CENTER, title, Face::Strong, 15.0, primary(), self.w);
        if !note.is_empty() {
            let room = (self.w - title_w - 16.0).max(0.0);
            self.text(self.right(), self.y + 11.0, Align2::RIGHT_CENTER, note, Face::Text, 11.0, muted(), room);
        }
        self.y += 22.0;
        self.fill(self.x, self.y - 1.0, self.w, 2.0, ink);
        self.y += 1.0;
    }

    /// Column header row. `cols` is (width, name), laid out from the right; the first column takes the rest.
    fn head(&mut self, first: &str, cols: &[(f32, &str)]) {
        let y = self.y + 10.0;
        let mut x = self.right();
        for &(w, name) in cols.iter().rev() {
            self.text(x, y, Align2::RIGHT_CENTER, name, Face::Text, 11.0, muted(), w);
            x -= w;
        }
        if !first.is_empty() {
            self.text(self.x, y, Align2::LEFT_CENTER, first, Face::Text, 11.0, muted(), x - self.x);
        }
        self.y += 20.0;
        hline(self.ui, egui::Rangef::new(self.x, self.right()), self.y - 1.0);
    }

    /// One row of numbers: the name aligned left, the numbers aligned right in straight columns.
    fn row(&mut self, indent: f32, first: &str, color: Color32, cols: &[(f32, &str)]) {
        let y = self.y + ROW / 2.0;
        let mut x = self.right();
        for &(w, value) in cols.iter().rev() {
            self.text(x, y, Align2::RIGHT_CENTER, value, Face::Num, 13.0, color, w);
            x -= w;
        }
        let room = (x - self.x - indent - 8.0).max(0.0);
        self.text(self.x + indent, y, Align2::LEFT_CENTER, first, Face::Text, 13.0, color, room);
        self.y += ROW;
    }

    fn kv(&mut self, name: &str, value: &str) {
        // The number takes exactly its own width and the name gets the rest: name length varies with the language.
        let room = galley(self.ui, value, Face::Num, 13.0, primary(), self.w * 0.6).size().x + 4.0;
        self.row(0.0, name, primary(), &[(room, value)]);
    }

    /// A grid of label and number pairs, `n` pairs per row.
    fn pairs(&mut self, n: usize, pairs: &[(&str, String)]) {
        // The gutter is narrower than the one between two columns so four pairs still have room for "76 h 25 min".
        let gutter = 16.0;
        let w = (self.w - gutter * (n - 1) as f32) / n as f32;
        for chunk in pairs.chunks(n) {
            let y = self.y + 11.0;
            for (i, (name, value)) in chunk.iter().enumerate() {
                let x = self.x + i as f32 * (w + gutter);
                // The label takes exactly its own width, the number gets the rest.
                let label = galley(self.ui, name, Face::Text, 13.0, muted(), w * 0.6);
                let room = w - label.size().x - 8.0;
                put(self.ui, pos2(x, y), Align2::LEFT_CENTER, label);
                self.text(x + w, y, Align2::RIGHT_CENTER, value, Face::Num, 13.0, primary(), room);
            }
            self.y += 22.0;
            hline(self.ui, egui::Rangef::new(self.x, self.right()), self.y - 1.0);
        }
    }

    /// Proportion bar; the unused part is the panel background.
    fn bar(&mut self, height: f32, parts: &[(f32, Color32)]) {
        self.fill(self.x, self.y, self.w, height, panel());
        let mut used = 0.0;
        for &(frac, color) in parts {
            let frac = sane(frac).min(1.0 - used);
            self.fill(self.x + used * self.w, self.y, frac * self.w, height, color);
            used += frac;
        }
        self.y += height;
    }
}

fn sane(v: f32) -> f32 {
    if v.is_finite() && v > 0.0 { v } else { 0.0 }
}

fn ratio(a: u64, b: u64) -> f32 {
    if b == 0 { 0.0 } else { (a as f64 / b as f64) as f32 }
}

/// A decimal number in the current language.
fn dec(v: f32, digits: usize) -> String {
    if v.is_finite() { theme::num(v.into(), digits) } else { NONE.into() }
}

fn temp(t: Option<f32>) -> String {
    t.filter(|t| t.is_finite()).map_or_else(|| NONE.into(), |t| format!("{t:.0}°C"))
}

fn watts(w: Option<f32>) -> String {
    w.filter(|w| w.is_finite()).map_or_else(|| NONE.into(), |w| format!("{} W", dec(w, 1)))
}

fn mhz(m: u16) -> String {
    if m == 0 { NONE.into() } else { theme::count(m.into()) }
}

/// From one day up, show days and hours: "101 h 05 min" does not fit the column in a 1100 window.
fn uptime(secs: f64) -> String {
    if !(secs >= 86_400.0 && secs.is_finite()) {
        return theme::dur(secs);
    }
    let hours = (secs / 3600.0) as u64;
    let h = format!("{:02}", hours % 24);
    trn(hours / 24, key("1 day {h} h"), key("{n} days {h} h"), &[("h", &h)])
}

pub fn show(ui: &mut Ui, hist: &History, s: &Snapshot) {
    let view = ui.available_height();
    egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
        let x = ui.max_rect().left() + PAD;
        let w = (ui.max_rect().width() - 2.0 * PAD).max(200.0);
        let top = ui.cursor().top();
        let mut page = Page { ui, x, y: top, w };
        cpu(&mut page, s);
        cores(&mut page, &s.sys.cpu.cores);
        type Section = fn(&mut Page, &Snapshot);
        let columns: &[&[Section]] = if w >= THREE_COLS {
            &[&[memory, pressure], &[storage, network], &[gpus, power, sensors]]
        } else if w >= TWO_COLS {
            &[&[memory, pressure, power], &[storage, network, gpus, sensors]]
        } else {
            &[&[memory, pressure, storage, network, gpus, power, sensors]]
        };
        let (start, n) = (page.y, columns.len() as f32);
        let each = (w - GUTTER * (n - 1.0)) / n;
        let mut bottom = start;
        for (i, sections) in columns.iter().enumerate() {
            let mut col = Page { ui: &mut *page.ui, x: x + i as f32 * (each + GUTTER), y: start, w: each };
            for section in *sections {
                section(&mut col, s);
            }
            bottom = bottom.max(col.y);
        }
        // Only fills the spare space of a tall window: content already longer than the view gets nothing added.
        let room = view - (bottom - top) - PAD;
        let mut tail = Page { ui, x, y: bottom, w };
        traces(&mut tail, hist, s, room);
        let bottom = tail.y;
        ui.allocate_rect(Rect::from_min_max(pos2(x, top), pos2(x + w, bottom + PAD)), egui::Sense::hover());
    });
}

fn cpu(p: &mut Page, s: &Snapshot) {
    let y = &s.sys;
    let c = &y.cpu;
    p.section(tr("CPU"), &c.model, hue(Res::Cpu));
    let n = if p.w >= 680.0 { 4 } else { 2 };
    p.pairs(
        n,
        &known([
            (key("Total"), theme::pct(c.total)),
            (key("User"), theme::pct(c.user)),
            (key("System"), theme::pct(c.system)),
            (key("I/O wait"), theme::pct(c.iowait)),
            (key("Interrupts"), theme::pct(c.irq)),
            (key("Stolen by VM"), theme::pct(c.steal)),
            (key("Package temp"), temp(c.pkg_temp)),
            (key("Throttling"), format!("{} ms/s", dec(c.throttle_ms, 0))),
            (key("Load, 1 min"), dec(y.load[0], 2)),
            (key("Load, 5 min"), dec(y.load[1], 2)),
            (key("Load, 15 min"), dec(y.load[2], 2)),
            (key("Uptime"), uptime(y.uptime)),
            (key("Process count"), theme::count(y.n_procs.into())),
            (key("Thread count"), theme::count(y.n_threads.into())),
            (key("Running"), theme::count(c.running.into())),
            (key("Blocked"), theme::count(c.blocked.into())),
        ]),
    );
    if let Some(name) = &y.sched_ext {
        p.kv(tr("Scheduler"), &trf("{name} (sched_ext)", &[("name", name)]));
    }
}

fn cores(p: &mut Page, cores: &[Core]) {
    if cores.is_empty() {
        return;
    }
    let hot = cores.iter().any(|c| c.throttled);
    let note = if hot {
        tr("load, MHz, °C; yellow bar: thermal throttling")
    } else if LINUX {
        tr("load, MHz, °C")
    } else {
        tr("load, MHz")
    };
    p.section(tr("Cores"), note, hue(Res::Cpu));
    // Only split into 16, 8, 4 or 2 so that two groups of 16 cores leave no uneven row.
    let cols = [16, 8, 4].into_iter().find(|&n| p.w / n as f32 >= 80.0).unwrap_or(2);
    let cell = p.w / cols as f32;
    for (kind, name) in
        [(CoreKind::P, key("P-core")), (CoreKind::E, key("E-core")), (CoreKind::Plain, key("Plain cores"))]
    {
        let group: Vec<(usize, &Core)> = cores.iter().enumerate().filter(|(_, c)| c.kind == kind).collect();
        if group.is_empty() {
            continue;
        }
        // A machine without P and E cores needs no group label.
        if group.len() < cores.len() || kind != CoreKind::Plain {
            p.text(p.x, p.y + 12.0, Align2::LEFT_CENTER, tr(name), Face::Strong, 13.0, primary(), p.w);
            p.y += 22.0;
        } else {
            p.y += 4.0;
        }
        for row in group.chunks(cols) {
            for (i, &(id, core)) in row.iter().enumerate() {
                core_cell(p, p.x + i as f32 * cell, cell, id, core);
            }
            p.y += 48.0;
        }
    }
}

fn core_cell(p: &mut Page, x: f32, cell: f32, id: usize, c: &Core) {
    let y = p.y;
    let (left, right) = (x + 8.0, x + cell - 8.0);
    let w = right - left;
    if c.throttled {
        p.fill(x, y + 2.0, 3.0, 42.0, caution());
    } else {
        vline(p.ui, x, egui::Rangef::new(y + 2.0, y + 44.0));
    }
    p.text(left, y + 10.0, Align2::LEFT_CENTER, &id.to_string(), Face::Num, 11.0, muted(), w);
    p.text(right, y + 10.0, Align2::RIGHT_CENTER, &theme::pct(c.busy), Face::NumStrong, 13.0, primary(), w);
    let busy = sane(c.busy / 100.0).min(1.0);
    p.fill(left, y + 20.0, w, 8.0, panel());
    p.fill(left, y + 20.0, w * busy, 8.0, hue(Res::Cpu));
    p.text(left, y + 37.0, Align2::LEFT_CENTER, &mhz(c.mhz), Face::Num, 11.0, muted(), w);
    if !LINUX {
        return;
    }
    let t = temp(c.temp.map(f32::from));
    p.text(right, y + 37.0, Align2::RIGHT_CENTER, &t, Face::Num, 11.0, muted(), w);
}

fn memory(p: &mut Page, s: &Snapshot) {
    let m = &s.sys.mem;
    let (total, avail, ink) = (theme::bytes(m.total), theme::bytes(m.avail), hue(Res::Mem));
    p.section(tr("Memory"), &trf("{total} total, {avail} available", &[("total", &total), ("avail", &avail)]), ink);
    // The kernel's Cached already includes shmem, so subtract it.
    let cache = m.cached.saturating_sub(m.shmem);
    let told = [m.anon, cache, m.shmem, m.free].into_iter().fold(0u64, u64::saturating_add);
    let parts = [
        // Elsewhere there is one number for everything in use.
        (if LINUX { key("Programs (anon)") } else { key("Used") }, m.anon, ink),
        (key("File cache"), cache, theme::mix(panel(), ink, 0.6)),
        (key("Shared (shmem)"), m.shmem, theme::mix(panel(), ink, 0.35)),
        (key("Kernel and other"), m.total.saturating_sub(told), rule()),
        (key("Free"), m.free, panel()),
    ];
    p.y += 8.0;
    p.bar(20.0, &parts.map(|(_, b, color)| (ratio(b, m.total), color)));
    p.y += 4.0;
    for (name, b, color) in parts.into_iter().filter(|p| measured(p.0)) {
        p.fill(p.x, p.y + 7.0, 10.0, 10.0, color);
        if color == panel() {
            let swatch = Rect::from_min_size(pos2(p.x, p.y + 7.0), vec2(10.0, 10.0));
            p.ui.painter().rect_stroke(swatch, 0.0, (1.0, rule()), egui::StrokeKind::Inside);
        }
        p.row(18.0, tr(name), primary(), &[(88.0, &theme::bytes(b)), (56.0, &theme::pct(ratio(b, m.total) * 100.0))]);
    }
    if LINUX {
        p.row(18.0, tr("Waiting to be written"), muted(), &[(88.0, &theme::bytes(m.dirty)), (56.0, "")]);
    }
    if m.oom_60s > 0 {
        p.row(18.0, tr("Killed for lack of RAM, last 60 s"), danger(), &[(56.0, &theme::count(m.oom_60s.into()))]);
    }
    if m.oom_limit_60s > 0 {
        let n = theme::count(m.oom_limit_60s.into());
        p.row(18.0, tr("Killed at its own RAM limit, last 60 s"), primary(), &[(56.0, &n)]);
    }

    let used = format!("{} / {}", theme::bytes(m.swap_used), theme::bytes(m.swap_total));
    p.section(tr("Swap"), if m.swap_total == 0 { tr("no swap") } else { "" }, ink);
    if m.swap_total > 0 {
        p.y += 8.0;
        p.bar(8.0, &[(ratio(m.swap_used, m.swap_total), ink)]);
        p.kv(tr("Used"), &used);
    }
    for (name, value) in
        known([(key("Swapped in"), theme::rate(m.swap_in)), (key("Swapped out"), theme::rate(m.swap_out))])
    {
        p.kv(name, &value);
    }
    if let Some(z) = &m.zram {
        let times = if z.compr == 0 { NONE.into() } else { format!("{}×", dec(ratio(z.orig, z.compr), 1)) };
        p.kv(tr("zram: original data"), &theme::bytes(z.orig));
        p.kv(tr("zram: compressed"), &theme::bytes(z.compr));
        p.kv(tr("zram: compression ratio"), &times);
        p.kv(tr("zram: RAM used"), &theme::bytes(z.used));
    }
}

fn pressure(p: &mut Page, s: &Snapshot) {
    if !LINUX {
        return;
    }
    let psi = &s.sys.psi;
    p.section(tr("Pressure (PSI)"), tr("share of time spent waiting"), muted());
    if !psi.ok {
        p.row(0.0, tr("This machine does not expose PSI."), muted(), &[]);
        return;
    }
    let w = ((p.w - 56.0) / 4.0).min(80.0);
    p.head("", &[(w, tr("Some 10s")), (w, tr("Full 10s")), (w, tr("Some 1s")), (w, tr("Full 1s"))]);
    for (name, v) in [(tr("CPU"), &psi.cpu), (tr("RAM"), &psi.mem), (tr("Disk"), &psi.io)] {
        let [a, b, c, d] = [v.some10, v.full10, v.some, v.full].map(theme::pct);
        p.row(0.0, name, primary(), &[(w, &a), (w, &b), (w, &c), (w, &d)]);
    }
    p.row(0.0, tr("IRQ"), primary(), &[(w, NONE), (w, &theme::pct(psi.irq_full10)), (w, NONE), (w, NONE)]);
}

fn power(p: &mut Page, s: &Snapshot) {
    let pw = &s.sys.power;
    let bat = s.sys.bat.as_ref();
    if pw.src == PowerSrc::None && bat.is_none() {
        return;
    }
    p.section(tr("Power and battery"), "", muted());
    match pw.src {
        PowerSrc::None => {}
        PowerSrc::Rapl => p.kv(tr("CPU package (RAPL)"), &watts(pw.watts)),
        PowerSrc::Battery => p.kv(tr("Whole machine (from battery)"), &watts(pw.watts)),
    }
    if pw.src != PowerSrc::None {
        p.kv(tr("Lowest in 10 minutes"), &watts(pw.floor));
    }
    if let Some(b) = bat {
        let status = match b.status {
            BatStatus::Unknown => tr("Unknown"),
            BatStatus::Charging => tr("Charging"),
            BatStatus::Discharging => tr("Discharging"),
            BatStatus::NotCharging => tr("Plugged in, not charging"),
            BatStatus::Full => tr("Full"),
        };
        p.kv(tr("Battery"), status);
        p.y += 4.0;
        p.bar(8.0, &[(b.pct / 100.0, accent())]);
        p.kv(tr("Battery level"), &theme::pct(b.pct));
        p.kv(tr("Discharge power"), &watts(b.watts));
        p.kv(tr("Battery health"), &b.health.map_or_else(|| NONE.into(), theme::pct));
        let left = b.eta_min.filter(|m| m.is_finite()).map(|m| theme::dur(f64::from(m) * 60.0));
        p.kv(tr("Time left"), left.as_deref().unwrap_or(NONE));
    }
}

fn storage(p: &mut Page, s: &Snapshot) {
    if !s.sys.disks.is_empty() {
        p.section(tr("Disk"), "", hue(Res::Disk));
        let cols = [86.0, 86.0, 44.0, 44.0];
        // Load and temperature of a disk are known on Linux only.
        let n = if LINUX { 4 } else { 2 };
        let titles = [(cols[0], tr("Read")), (cols[1], tr("Write")), (cols[2], tr("Busy")), (cols[3], tr("Temp"))];
        p.head(tr("Device"), &titles[..n]);
        for d in &s.sys.disks {
            let values = [theme::rate(d.read), theme::rate(d.write), theme::pct(d.busy), temp(d.temp)];
            let row: [(f32, &str); 4] = std::array::from_fn(|i| (cols[i], values[i].as_str()));
            p.row(0.0, &d.name, primary(), &row[..n]);
        }
    }
    if !s.sys.mounts.is_empty() {
        p.section(tr("Space"), "", hue(Res::Disk));
        p.head(tr("Mount point"), &[(80.0, tr("Used")), (80.0, tr("Total")), (48.0, tr("Full"))]);
        for m in s.sys.mounts.iter() {
            let full = ratio(m.used, m.total);
            let (used, total) = (theme::bytes(m.used), theme::bytes(m.total));
            p.row(0.0, &m.at, primary(), &[(80.0, &used), (80.0, &total), (48.0, &theme::pct(full * 100.0))]);
            p.y -= 3.0;
            p.bar(4.0, &[(full, hue(Res::Disk))]);
            let dev = format!("{}, {}", m.dev, m.fs);
            p.text(p.x, p.y + 9.0, Align2::LEFT_CENTER, &dev, Face::Text, 11.0, muted(), p.w);
            p.y += 22.0;
        }
    }
}

fn network(p: &mut Page, s: &Snapshot) {
    if s.sys.nets.is_empty() {
        return;
    }
    p.section(tr("Network"), "", hue(Res::Net));
    p.head(tr("Interface"), &[(88.0, tr("Kind")), (86.0, tr("Receive")), (86.0, tr("Send"))]);
    for n in &s.sys.nets {
        let kind = match n.kind {
            NetKind::Phys => tr("physical").to_owned(),
            NetKind::Tunnel => tr("tunnel").to_owned(),
            NetKind::Virt => trn(n.links.into(), key("1 link"), key("{n} links"), &[]),
        };
        // The row that merges virtual links has a name given by mach, not a device name.
        let name = if n.kind == NetKind::Virt { tr("virtual") } else { &n.name };
        let name = if n.up { name.to_owned() } else { trf("{name} (down)", &[("name", &name)]) };
        let color = if n.up { primary() } else { muted() };
        p.row(0.0, &name, color, &[(88.0, &kind), (86.0, &theme::rate(n.rx)), (86.0, &theme::rate(n.tx))]);
    }
}

fn gpus(p: &mut Page, s: &Snapshot) {
    if s.sys.gpus.is_empty() {
        return;
    }
    p.section(tr("GPU"), "", hue(Res::Gpu));
    let w = [48.0, 52.0, 60.0, 56.0];
    p.head(tr("VRAM"), &[(w[0], tr("Load")), (w[1], tr("Temp")), (w[2], tr("Power")), (w[3], tr("MHz"))]);
    for g in &s.sys.gpus {
        p.text(p.x, p.y + 12.0, Align2::LEFT_CENTER, &g.name, Face::Strong, 13.0, primary(), p.w);
        p.y += 22.0;
        p.bar(6.0, &[(g.util / 100.0, hue(Res::Gpu))]);
        // An integrated GPU has no memory of its own: the total is 0.
        let mem = if g.mem_total == 0 {
            NONE.into()
        } else {
            format!("{} / {}", theme::bytes(g.mem_used), theme::bytes(g.mem_total))
        };
        let room = p.w - w.iter().sum::<f32>();
        if g.asleep {
            // A sleeping card is not queried so it has no numbers: only the known total VRAM is left.
            let total = if g.mem_total == 0 { NONE.into() } else { theme::bytes(g.mem_total) };
            let y = p.y;
            p.row(0.0, "", muted(), &[(w.iter().sum(), tr(crate::strata::NO_LOAD))]);
            p.text(p.x, y + ROW / 2.0, Align2::LEFT_CENTER, &total, Face::Num, 13.0, muted(), room);
            continue;
        }
        let values = [theme::pct(g.util), temp(g.temp), watts(g.watts), g.mhz.map_or_else(|| NONE.into(), mhz)];
        let row: [(f32, &str); 4] = std::array::from_fn(|i| (w[i], values[i].as_str()));
        let y = p.y;
        p.row(0.0, "", primary(), &row);
        p.text(p.x, y + ROW / 2.0, Align2::LEFT_CENTER, &mem, Face::Num, 13.0, primary(), room);
    }
}

fn sensors(p: &mut Page, s: &Snapshot) {
    if s.sys.sensors.is_empty() {
        return;
    }
    p.section(tr("Temperatures and fans"), "", muted());
    for x in s.sys.sensors.iter() {
        let value = match (x.value.is_finite(), x.fan) {
            (false, _) => NONE.into(),
            (true, true) => {
                let n = theme::count(x.value.max(0.0).round() as u64);
                trf("{n} rpm", &[("n", &n)])
            }
            (true, false) => temp(Some(x.value)),
        };
        p.row(0.0, &x.label, primary(), &[(128.0, &value)]);
    }
}

/// (newest seq, viewed seq, number of lines) and the series of numbers of each line.
type Traces = ((u64, u64, usize), std::sync::Arc<Vec<Vec<f32>>>);

/// Height of the section header and the row of `traces`, not counting the lines.
const TRACE_HEAD: f32 = 35.0;

/// History of each disk, network card, GPU and sensor: the history column only draws totals or nothing at all.
/// When `room` is not enough for every line, show the first ones that fit.
fn traces(p: &mut Page, hist: &History, s: &Snapshot, room: f32) {
    type Get<'a> = Box<dyn Fn(&Snapshot) -> Option<f32> + 'a>;
    type Top = fn(f32) -> String;
    let sys = &s.sys;
    // (name, how to read one tick, fixed scale, how to write the peak, color)
    let mut lines: Vec<(&str, Get, Option<f32>, Top, Color32)> = Vec::new();
    for d in &sys.disks {
        let get = move |o: &Snapshot| o.sys.disks.iter().find(|x| x.name == d.name).map(|x| x.read + x.write);
        lines.push((&d.name, Box::new(get), None, theme::rate, hue(Res::Disk)));
    }
    for n in &sys.nets {
        let get = move |o: &Snapshot| o.sys.nets.iter().find(|x| x.name == n.name).map(|x| x.rx + x.tx);
        let name = if n.kind == NetKind::Virt { tr("virtual") } else { &n.name };
        lines.push((name, Box::new(get), None, theme::rate, hue(Res::Net)));
    }
    // GPUs and sensors can share a name, so look them up by position and use the name only to check.
    for (i, g) in sys.gpus.iter().enumerate() {
        let get = move |o: &Snapshot| o.sys.gpus.get(i).filter(|x| x.name == g.name && !x.asleep).map(|x| x.util);
        lines.push((&g.name, Box::new(get), Some(100.0), theme::pct, hue(Res::Gpu)));
    }
    for (i, t) in sys.sensors.iter().enumerate() {
        let get = move |o: &Snapshot| o.sys.sensors.get(i).filter(|x| x.label == t.label).map(|x| x.value);
        let (scale, top): (_, Top) = if t.fan {
            (None, |v| trf("{n} rpm", &[("n", &theme::count(v.round() as u64))]))
        } else {
            (Some(100.0), |v| temp(Some(v)))
        };
        lines.push((&t.label, Box::new(get), scale, top, accent()));
    }
    let fit = ((room - TRACE_HEAD) / ROW).max(0.0) as usize;
    lines.truncate(fit);
    if lines.is_empty() {
        return;
    }
    let row = ((room - TRACE_HEAD) / lines.len() as f32).min(80.0);
    let note = trf("10 minutes to {time}", &[("time", &theme::clock(s.wall))]);
    p.section(tr("History"), &note, muted());
    // ponytail: treats seq as contiguous, like the app chart.
    let newest = hist.get(0).map_or(0, |h| h.seq);
    let back = usize::try_from(newest.saturating_sub(s.seq)).unwrap_or(0);
    let (name_w, top_w) = ((p.w * 0.25).min(180.0), 128.0);
    // Only reread the history when the data or the number of lines changes, not on every frame.
    let id = egui::Id::unique("mach-traces");
    let key = (newest, s.seq, lines.len());
    let cached = p.ui.data(|d| d.get_temp::<Traces>(id)).filter(|c| c.0 == key);
    let all = cached.unwrap_or_else(|| {
        let series = lines.iter().map(|(_, get, ..)| {
            // Gap tick, sleeping card, absent device: leave a break in the line, do not draw it as 0.
            let of = |o: &Snapshot| get(o).filter(|v| !o.gap && v.is_finite()).map_or(-1.0, |v| v.max(0.0));
            let mut out = Vec::new();
            hist.series(of, back, POINTS, PER_POINT, &mut out);
            out
        });
        let all: Traces = (key, std::sync::Arc::new(series.collect()));
        p.ui.data_mut(|d| d.insert_temp(id, all.clone()));
        all
    });
    for ((name, _, scale, top, ink), data) in lines.into_iter().zip(all.1.iter()) {
        let peak = data.iter().copied().fold(-1.0, f32::max);
        let y = p.y + row / 2.0;
        p.text(p.x, y, Align2::LEFT_CENTER, name, Face::Text, 13.0, primary(), name_w - 8.0);
        let plot = Rect::from_min_max(pos2(p.x + name_w, p.y + 3.0), pos2(p.right() - top_w, p.y + row - 3.0));
        spark(p.ui, plot, data, scale.unwrap_or(peak).max(1.0), ink);
        let peak = if peak < 0.0 { NONE.into() } else { trf("peak {top}", &[("top", &top(peak))]) };
        p.text(p.right(), y, Align2::RIGHT_CENTER, &peak, Face::Num, 11.0, muted(), top_w - 8.0);
        p.y += row;
    }
}
