//! The Apps table, the details pane and the action buttons on an app. Contract: docs/PLAN.md section 3.3, 5, 7.4.
//! It is a child module of `tables` so it can share the confirm box, `run` and the filter box without exposing fields.

use super::*;
use crate::history::{CPU_K, History};
use crate::i18n::trn;
use crate::model::{AppKind, Cov, Sys};
use crate::theme::Res;

/// The longest an expected state lives: quota and frozen are only read back every 5 seconds.
const WANT_SECS: f64 = 6.0;
const QUOTAS: [u32; 4] = [25, 50, 100, 200];
/// Replaces the percentages when a sched_ext scheduler may ignore `cpu.max`.
const CORES: [u32; 3] = [1, 2, 4];
/// The most processes listed under an app.
const KIDS_MAX: usize = 12;
/// App names are longer than process names and also carry "×n" and the state, so they need more room than
/// in the Processes table.
const NAME_MIN: f32 = 180.0;
/// The state gets its room before the name, but the name keeps this much so the app can be recognised.
const NAME_KEEP: f32 = 48.0;
/// History line: 200 points, each covering 3 ticks of 1 second, so 10 minutes.
pub(crate) const POINTS: usize = 200;
pub(crate) const PER_POINT: usize = 3;
/// CPU strip in the table: this many of the latest ticks, one cell per tick.
const TREND: usize = 120;
/// Below this (percent of one core) a cell of the strip looks like 0.
const QUIET: f32 = 5.0;

const WATT_NOTE: &str =
    key("Watts cannot be measured: RAPL needs root and the battery is not discharging. This is a share by CPU time.");
const NO_UNIT: &str = key("No systemd unit, so it cannot be controlled.");
const GONE: &str = key("No longer running.");

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AppCol {
    Name,
    Kind,
    Procs,
    Trend,
    Cpu,
    Ram,
    Swap,
    Disk,
    Net,
    Gpu,
    Power,
}

const fn col(key: AppCol, title: &'static str, width: f32, drop: u8, right: bool) -> Column<AppCol> {
    // A number column sorts descending on the first click, a text column ascending.
    Column { key, title, width, drop, right, desc_first: right, plain: matches!(key, AppCol::Trend) }
}

/// Drop order when narrow: Kind, Swap, GPU, Power, Disk first (the details pane still has them all), then the
/// CPU strip.
const COLS: [Column<AppCol>; 11] = [
    col(AppCol::Name, key("Name"), 0.0, 0, false),
    col(AppCol::Kind, key("Kind"), 84.0, 10, false),
    col(AppCol::Procs, key("Procs"), 66.0, 3, true),
    col(AppCol::Trend, key("CPU, last 2 min"), 100.0, 5, false),
    col(AppCol::Cpu, key("CPU"), 60.0, 0, true),
    col(AppCol::Ram, key("RAM"), 72.0, 0, true),
    col(AppCol::Swap, key("Swap"), 72.0, 9, true),
    col(AppCol::Disk, key("Disk/s"), 78.0, 6, true),
    col(AppCol::Net, key("Net/s"), 78.0, 4, true),
    col(AppCol::Gpu, key("GPU"), 46.0, 8, true),
    col(AppCol::Power, key("Power"), 54.0, 7, true),
];

fn kind_name(k: AppKind) -> &'static str {
    match k {
        AppKind::Desktop => key("Window"),
        AppKind::Service => key("Service"),
        AppKind::Command => key("Command"),
        AppKind::Container => key("Container"),
        AppKind::Session => key("Session"),
        AppKind::System => key("System"),
        AppKind::Kernel => key("Kernel"),
        AppKind::Other => key("Other"),
    }
}

pub(super) fn find_app<'a>(apps: &'a [App], key: &str) -> Option<&'a App> {
    apps.binary_search_by(|a| (*a.key).cmp(key)).ok().and_then(|i| apps.get(i))
}

/// Why it must not be limited, frozen or ended. Returns a key.
fn blocked(a: &App) -> Option<&'static str> {
    if LINUX && a.units.is_empty() { Some(NO_UNIT) } else { act::reason(a.guard) }
}

/// Text of the confirm box for an app, rebuilt every frame from the live snapshot.
pub(super) fn prompt(live: &Snapshot, id: &str, name: &str, freeze: bool) -> Result<Prompt, Msg> {
    let name = display_name(id, name);
    let text = |s: &str| Arg::Text(s.into());
    let Some(a) = find_app(&live.apps, id) else { return Err(gone(&name)) };
    if let Some(why) = blocked(a) {
        let why = text(tr(why).trim_end_matches('.'));
        return Err(Msg::new("Closed the question about {name}: {why}.").with("name", text(&name)).with("why", why));
    }
    let (yes, body) = if freeze {
        let body = match a.kind {
            AppKind::Desktop => tr("Its windows will stop responding until you thaw it."),
            _ => tr("Every copy of it stops until you thaw it."),
        };
        (trf("Freeze {name}", &[("name", &name)]), body)
    } else {
        let n = u64::from(a.n_procs);
        let yes = trn(n, key("End {name} (1 process)"), key("End {name} ({n} processes)"), &[("name", &name)]);
        // A command's unit is the whole terminal window (a tmux scope), so the shell inside goes with it.
        let body = match a.kind {
            AppKind::Command if LINUX => {
                tr("The terminal holding it closes too, shell included. Unsaved data may be lost.")
            }
            _ if cfg!(windows) => {
                tr("Its windows are asked to close, so it can still offer to save. Without a window it ends at once.")
            }
            _ => tr("All its processes are stopped, unsaved data may be lost."),
        };
        (yes, body)
    };
    Ok(Prompt { title: question(&yes), body, session: false, yes })
}

fn gone(name: &str) -> Msg {
    Msg::new("{name} is no longer running.").with("name", Arg::Text(name.into()))
}

#[derive(Clone, Copy)]
enum Op {
    Quota(Option<u32>),
    Cores(u32),
    Freeze(bool),
    End,
}

/// A state that was just set and that the numbers read back do not show yet.
#[derive(Clone, Copy)]
pub(super) enum Want {
    /// None: drop both the percentage and the core count.
    Quota(Option<u32>),
    Cores(u32),
    Frozen(bool),
}

impl Want {
    fn met(self, a: &App) -> bool {
        match self {
            Want::Quota(None) => a.quota.is_none() && a.cores.is_none(),
            Want::Cores(n) => a.cores == Some(n as u16),
            Want::Quota(Some(q)) => a.quota.is_some_and(|v| (v - q as f32).abs() < 0.5),
            Want::Frozen(on) => a.frozen == on,
        }
    }
}

/// The limit and freeze state to show.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Held {
    quota: Option<f32>,
    cores: Option<u16>,
    frozen: bool,
}

impl Held {
    fn of(a: &App) -> Self {
        Self { quota: a.quota, cores: a.cores, frozen: a.frozen }
    }

    /// The limit as text. The core count wins: when it is set, a leftover percentage is just an ignored number.
    fn limit(self) -> Option<String> {
        let cores = |n: u16| trn(n.into(), key("1 core"), key("{n} cores"), &[]);
        self.cores.map(cores).or_else(|| self.quota.map(theme::pct))
    }
}

#[derive(Clone)]
struct Kid {
    p: Proc,
    dead: bool,
}

#[derive(Clone)]
struct AppRow {
    app: App,
    /// Disappeared while the order was being held.
    dead: bool,
    /// Empty while the row is closed.
    kids: Vec<Kid>,
    /// Number of the app's processes that have no line of their own.
    hidden: usize,
}

#[derive(Clone, Copy)]
enum Line {
    App(usize),
    Kid(usize, usize),
    More(usize),
}

struct Seen {
    apps: Arc<[App]>,
    procs: Arc<[Proc]>,
    cursor: Option<u64>,
    filter: String,
    sort: Sort<AppCol>,
    opens: u32,
    /// The order by name and kind, and the filter box, follow the text on screen.
    lang: &'static str,
}

struct Chart {
    app: Str,
    newest: u64,
    at: u64,
    /// Newest first; negative means the app was not in the snapshot at that time.
    cpu: Vec<f32>,
    ram: Vec<f32>,
}

enum Jump {
    Proc(ProcKey),
    /// Filter the Processes tab by app key.
    All(Str),
}

/// CPU strips of the visible apps in one image: a row per app, the newest tick in the last column.
struct Trend {
    at: u64,
    dark: bool,
    apps: Vec<Str>,
    tex: egui::TextureHandle,
}

/// A choice from an app's right-click menu.
enum Pick {
    Toggle,
    List,
    Op(Op),
}

pub struct State {
    sort: Sort<AppCol>,
    rows: Vec<AppRow>,
    lines: Vec<Line>,
    cache: Option<Seen>,
    stale: bool,
    pub selected: Option<Str>,
    open: HashSet<Str>,
    opens: u32,
    /// The latest record of the selected app, so it can still be named after it has exited.
    last_seen: App,
    reveal: bool,
    to_top: bool, // scroll back to the first row on the next frame
    offset: f32,
    wants: Vec<(Str, Want, f64)>,
    chart: Option<Chart>,
    trend: Option<Trend>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            sort: Sort { key: AppCol::Cpu, desc: true },
            rows: Vec::new(),
            lines: Vec::new(),
            cache: None,
            stale: false,
            selected: None,
            open: HashSet::new(),
            opens: 0,
            last_seen: App::default(),
            reveal: false,
            to_top: false,
            offset: 0.0,
            wants: Vec::new(),
            chart: None,
            trend: None,
        }
    }
}

impl State {
    pub(super) fn expect(&mut self, app: Str, want: Want, now: f64) {
        // A percentage and a core count are both CPU limits: the one set later replaces the other.
        let frozen = |w: &Want| matches!(w, Want::Frozen(_));
        self.wants.retain(|(k, w, _)| *k != app || frozen(w) != frozen(&want));
        self.wants.push((app, want, now));
    }

    /// Drop expectations that have come true or expired.
    fn expire(&mut self, ui: &Ui, live: &Snapshot) {
        let now = ui.input(|i| i.time);
        self.wants.retain(|(key, want, since)| {
            now - since < WANT_SECS && find_app(&live.apps, key).is_some_and(|a| !want.met(a))
        });
        if let Some(first) = self.wants.iter().map(|w| w.2).reduce(f64::min) {
            ui.ctx().request_repaint_after(Duration::from_secs_f64((first + WANT_SECS - now).max(0.0)));
        }
    }

    /// The selected app, when it is still running and not locked.
    fn free_app(&self, live: &Snapshot) -> Option<App> {
        let key = self.selected.as_ref()?;
        find_app(&live.apps, key).filter(|a| blocked(a).is_none()).cloned()
    }

    /// The numbers read, overridden by expectations that are still pending.
    fn state_of(&self, a: &App) -> Held {
        let mut out = Held::of(a);
        for (_, want, _) in self.wants.iter().filter(|w| w.0 == a.key) {
            match *want {
                Want::Quota(q) => (out.quota, out.cores) = (q.map(|v| v as f32), None),
                Want::Cores(n) => out.cores = Some(n as u16),
                Want::Frozen(on) => out.frozen = on,
            }
        }
        out
    }

    /// Rebuild the CPU strips when there is a new tick or the visible list changes.
    fn trends(&mut self, ctx: &egui::Context, hist: &History, at: u64, apps: Vec<Str>) {
        let dark = theme::dark();
        if apps.is_empty() || self.trend.as_ref().is_some_and(|t| t.at == at && t.dark == dark && t.apps == apps) {
            return;
        }
        let mut px = vec![Color32::TRANSPARENT; TREND * apps.len()];
        for back in 0..TREND {
            let Some(s) = at.checked_sub(back as u64).and_then(|q| hist.at_seq(q)).filter(|s| !s.gap) else { continue };
            let absent = cpu_if_absent(s);
            for (row, key) in apps.iter().enumerate() {
                let cpu = find_app(&s.apps, key).map(|a| a.cpu).or(absent);
                if let Some(cpu) = cpu {
                    px[row * TREND + TREND - 1 - back] = theme::ramp(cpu / 100.0);
                }
            }
        }
        let img = egui::ColorImage::new([TREND, apps.len()], px);
        let tex = match self.trend.take() {
            Some(mut t) => {
                t.tex.set(img, egui::TextureOptions::NEAREST);
                t.tex
            }
            None => ctx.load_texture("mach-trend", img, egui::TextureOptions::NEAREST),
        };
        self.trend = Some(Trend { at, dark, apps, tex });
    }

    /// Keys of the apps in the order shown.
    #[cfg(test)]
    pub fn shown(&self) -> Vec<Str> {
        self.rows.iter().map(|r| r.app.key.clone()).collect()
    }

    fn toggle(&mut self, key: &Str) {
        if !self.open.remove(key) {
            self.open.insert(key.clone());
        }
        self.opens = self.opens.wrapping_add(1);
    }

    fn flatten(&mut self) {
        self.lines.clear();
        for (i, r) in self.rows.iter().enumerate() {
            self.lines.push(Line::App(i));
            if self.open.contains(&r.app.key) {
                self.lines.extend((0..r.kids.len()).map(|k| Line::Kid(i, k)));
                if r.hidden > 0 {
                    self.lines.push(Line::More(i));
                }
            }
        }
    }
}

/// Order between two apps; ties go by key so they do not jump between ticks.
fn app_order(a: &App, b: &App, sort: Sort<AppCol>) -> Ordering {
    let io = |a: &App| if a.io_cov == Cov::None { -1.0 } else { finite(a.io_r + a.io_w) };
    let power = |a: &App| (finite(a.watts.unwrap_or(0.0)), finite(a.power_share));
    let o = match sort.key {
        AppCol::Name => lower(&display_name(&a.key, &a.name)).cmp(lower(&display_name(&b.key, &b.name))),
        AppCol::Kind => tr(kind_name(a.kind)).cmp(tr(kind_name(b.kind))),
        AppCol::Procs => a.n_procs.cmp(&b.n_procs),
        AppCol::Cpu | AppCol::Trend => finite(a.cpu).total_cmp(&finite(b.cpu)),
        AppCol::Ram => a.mem.cmp(&b.mem),
        AppCol::Swap => a.swap.cmp(&b.swap),
        AppCol::Disk => io(a).total_cmp(&io(b)),
        AppCol::Net => finite(a.net_rx + a.net_tx).total_cmp(&finite(b.net_rx + b.net_tx)),
        AppCol::Gpu => finite(a.gpu).total_cmp(&finite(b.gpu)),
        AppCol::Power => {
            let (x, y) = (power(a), power(b));
            x.0.total_cmp(&y.0).then(x.1.total_cmp(&y.1))
        }
    };
    (if sort.desc { o.reverse() } else { o }).then_with(|| a.key.cmp(&b.key))
}

/// The filtered and sorted list; open rows carry their heaviest processes.
fn build_apps(snap: &Snapshot, q: &Query, sort: Sort<AppCol>, open: &HashSet<Str>) -> Vec<AppRow> {
    let mut apps: Vec<&App> = snap.apps.iter().filter(|a| q.hit_app(a)).collect();
    apps.sort_unstable_by(|a, b| app_order(a, b, sort));
    let mut kids: HashMap<&str, Vec<&Proc>> = HashMap::new();
    if !open.is_empty() {
        for p in snap.procs.iter().filter(|p| open.contains(&p.app)) {
            kids.entry(&p.app).or_default().push(p);
        }
    }
    // "Heavy" follows the column being sorted; for a column processes do not have, it is CPU.
    let key = match sort.key {
        AppCol::Ram => Col::Ram,
        AppCol::Disk => Col::Disk,
        AppCol::Net => Col::Net,
        AppCol::Gpu => Col::Gpu,
        _ => Col::Cpu,
    };
    apps.into_iter()
        .map(|a| {
            let mut mine = kids.remove(&*a.key).unwrap_or_default();
            mine.sort_unstable_by(|a, b| order(a, b, Sort { key, desc: true }));
            mine.truncate(KIDS_MAX);
            let hidden = (a.n_procs as usize).saturating_sub(mine.len());
            let kids = mine.into_iter().map(|p| Kid { p: p.clone(), dead: false }).collect();
            AppRow { app: a.clone(), dead: false, kids, hidden }
        })
        .collect()
}

/// Watts if they can be measured, otherwise the share by CPU.
fn power_text(a: &App) -> String {
    match a.watts.filter(|w| w.is_finite()) {
        Some(w) => format!("{} W", theme::pct(w).trim_end_matches('%')),
        None => theme::pct(a.power_share * 100.0),
    }
}

fn percent(v: f32) -> String {
    theme::pct(finite(v) * 100.0)
}

fn name_x(x: Rangef) -> f32 {
    x.min + PAD + INDENT
}

/// The CPU limit is measured to have no effect: the app is well over the limit and never throttled (sched_ext ignores
/// `cpu.max`). `cpu.max` is set per unit, so an app with several units gets that much once for each.
fn quota_ignored(a: &App) -> bool {
    let units = a.units.len().max(1) as f32;
    a.quota.is_some_and(|q| a.cpu > q * units * 1.25 + 5.0 && a.throttled < 1.0)
}

/// Small text next to the name; also the tail of the accessibility name. `true`: the limit is being ignored.
/// `brief`: the short form for when room is tight.
fn state_text(row: &AppRow, held: Held, brief: bool) -> (String, bool) {
    let mut state = Vec::new();
    if row.dead {
        state.push(tr("exited").to_owned());
    }
    if held.frozen {
        state.push(tr("frozen").to_owned());
    }
    // Only conclude when the limit shown is the one that was read together with this CPU number.
    let ignored = held.cores.is_none() && held.quota == row.app.quota && quota_ignored(&row.app);
    if let Some(q) = held.limit() {
        let text = match (ignored, brief) {
            (true, false) => key("{q} limit ignored"),
            (true, true) => key("{q} ignored"),
            (false, false) => key("limited to {q}"),
            (false, true) => key("max {q}"),
        };
        state.push(trf(text, &[("q", &q)]));
    }
    (state.join(", "), ignored)
}

/// Paint one app row; returns the cells that need a tooltip on hover.
#[allow(clippy::too_many_arguments)] // exactly what a row has
fn paint_app(
    ui: &Ui,
    rect: Rect,
    cols: &[(&Column<AppCol>, Rangef)],
    row: &AppRow,
    held: Held,
    ram: u64,
    paper: Color32,
    trend: Option<&Trend>,
) -> Vec<(Rangef, String)> {
    let a = &row.app;
    let faint = held.frozen || row.dead;
    let (ink, soft) = (if faint { muted() } else { primary() }, muted());
    let mid = rect.center().y;
    let mut tips = Vec::new();
    for &(c, x) in cols {
        let room = x.span() - 2.0 * PAD;
        // Faint text on a filled cell is hard to read, so a faint row has no cell fill.
        let hot = |s: String, level| heat(ui, rect, x, &s, paper, if faint { None } else { level }, ink);
        match c.key {
            AppCol::Name => {
                let (mut state, ignored) = state_text(row, held, false);
                let left = name_x(x);
                let small = |s: &str, width: f32| galley(ui, s, Face::Text, 11.0, soft, width);
                let mut count = (a.units.len() >= 2).then(|| small(&format!("×{}", a.units.len()), room));
                let count_w = count.as_ref().map_or(0.0, |g| g.size().x + 6.0);
                let mut avail = (x.max - PAD - left - count_w).max(0.0);
                // Short of room, the state switches to its short form before the name is cut: cutting the state's tail
                // loses the part that matters ("50% limit ign…"). Hovering shows it in full.
                let shown = display_name(&a.key, &a.name);
                let width = |s: &str| small(s, f32::INFINITY).size().x;
                let full_name = galley(ui, &shown, Face::Text, 14.0, ink, f32::INFINITY).size().x;
                let mut brief = None;
                // Ask the same text layout that will paint: adding up widths ourselves, half a pixel off would change
                // the form.
                if !state.is_empty() && small(&state, (avail - full_name - 6.0).max(0.0)).elided {
                    let short = state_text(row, held, true).0;
                    brief = Some(std::mem::replace(&mut state, short));
                }
                let need = if state.is_empty() { 0.0 } else { width(&state) + 6.0 };
                // Still tight: drop "×n" before letting the state be cut.
                if need > avail - NAME_KEEP && count.take().is_some() {
                    avail += count_w;
                }
                let want = need.min((avail - NAME_KEEP).max(0.0));
                let keep = (avail - want).max(0.0);
                let name = galley(ui, &shown, Face::Text, 14.0, ink, keep);
                let rest = (avail - name.size().x - 6.0).max(0.0);
                let color = if ignored { danger() } else { soft };
                let state_g = (!state.is_empty()).then(|| galley(ui, &state, Face::Text, 11.0, color, rest));
                if name.elided || brief.is_some() || state_g.as_ref().is_some_and(|g| g.elided) {
                    let state = brief.as_ref().unwrap_or(&state);
                    let full = if state.is_empty() { shown.to_string() } else { format!("{shown}, {state}") };
                    tips.push((x, full));
                }
                let mut at = left + name.size().x;
                cell(ui, Rangef::new(left - PAD, x.max), mid, false, name);
                for g in [count, state_g].into_iter().flatten() {
                    at += 6.0;
                    let w = g.size().x;
                    cell(ui, Rangef::new(at - PAD, x.max), mid + 0.5, false, g);
                    at += w;
                }
            }
            AppCol::Kind => cell(ui, x, mid, false, galley(ui, tr(kind_name(a.kind)), Face::Text, 12.0, soft, room)),
            AppCol::Procs => hot(theme::count(a.n_procs.into()), None),
            AppCol::Trend => {
                let Some(t) = trend else { continue };
                let Some(i) = t.apps.iter().position(|k| *k == a.key) else { continue };
                let v = (i as f32 + 0.5) / t.apps.len() as f32;
                let strip = Rect::from_x_y_ranges(x.min + 6.0..=x.max - 6.0, mid - 6.0..=mid + 6.0);
                let uv = Rect::from_min_max(pos2(0.0, v), pos2(1.0, v));
                ui.painter().rect_filled(strip, 0.0, panel());
                ui.painter().image(t.tex.id(), strip, uv, Color32::WHITE);
            }
            AppCol::Cpu => hot(cpu_text(a.cpu), cpu_level(a.cpu)),
            AppCol::Ram => hot(theme::bytes(a.mem), mem_level(a.mem, ram)),
            AppCol::Swap => hot(theme::bytes(a.swap), mem_level(a.swap, ram)),
            AppCol::Disk if a.io_cov == Cov::None => {
                dash_mark(ui, x, mid, soft);
                tips.push((x, tr("Could not read the disk numbers of this app.").into()));
            }
            AppCol::Disk => {
                hot(theme::bytes(whole(a.io_r + a.io_w)), disk_level(a.io_r + a.io_w));
                if a.io_cov == Cov::Partial {
                    // Hollow circle at the left edge of the cell: this number is incomplete.
                    ui.painter().circle_stroke(pos2(x.min + PAD + 3.0, mid), 2.5, Stroke::new(1.0, soft));
                    tips.push((
                        x,
                        tr("Only some processes of this app could be read, the real number may be higher.").into(),
                    ));
                }
            }
            AppCol::Net => hot(theme::bytes(whole(a.net_rx + a.net_tx)), net_level(a.net_rx + a.net_tx)),
            AppCol::Gpu => hot(theme::pct(a.gpu), gpu_level(a.gpu)),
            AppCol::Power => hot(power_text(a), None),
        }
    }
    tips
}

/// Child process row: indented, with a vertical line joining it to the app.
fn paint_kid(ui: &Ui, rect: Rect, cols: &[(&Column<AppCol>, Rangef)], k: &Kid, ram: u64, paper: Color32) {
    let p = &k.p;
    let ink = if k.dead { muted() } else { primary() };
    let mid = rect.center().y;
    for &(c, x) in cols {
        let hot = |s: String, level| heat(ui, rect, x, &s, paper, if k.dead { None } else { level }, ink);
        match c.key {
            AppCol::Name => {
                vline(ui, x.min + PAD + INDENT / 2.0, rect.y_range());
                let left = name_x(x) + INDENT;
                let room = (x.max - PAD - left).max(0.0);
                let name = galley(ui, &p.name, Face::Text, 13.0, ink, room);
                let used = name.size().x;
                cell(ui, Rangef::new(left - PAD, x.max), mid, false, name);
                let rest = room - used - 8.0;
                if rest >= 48.0 && !p.cmd.is_empty() {
                    let cmd = galley(ui, &p.cmd, Face::Text, 12.0, muted(), rest);
                    cell(ui, Rangef::new(left + used + 8.0 - PAD, x.max), mid, false, cmd);
                }
            }
            AppCol::Cpu => hot(cpu_text(p.cpu), cpu_level(p.cpu)),
            AppCol::Ram => hot(theme::bytes(p.mem), mem_level(p.mem, ram)),
            AppCol::Disk if p.io_ok => hot(theme::bytes(whole(p.io_r + p.io_w)), disk_level(p.io_r + p.io_w)),
            AppCol::Net if p.net_ok => hot(theme::bytes(whole(p.net_rx + p.net_tx)), net_level(p.net_rx + p.net_tx)),
            AppCol::Disk | AppCol::Net => dash_mark(ui, x, mid, muted()),
            AppCol::Gpu => hot(theme::pct(p.gpu), gpu_level(p.gpu)),
            AppCol::Kind | AppCol::Procs | AppCol::Trend | AppCol::Swap | AppCol::Power => {}
        }
    }
}

/// CPU of an app that is not in `s`, for drawing the strip. A trimmed snapshot keeps the `CPU_K` apps using the
/// most CPU, so a missing app cannot be heavier than app number `CPU_K`: if that one is light too, count it as 0.
/// Otherwise it is unknown, or the app was not running yet.
fn cpu_if_absent(s: &Snapshot) -> Option<f32> {
    let mut top: Vec<f32> = s.apps.iter().map(|a| finite(a.cpu)).collect();
    top.sort_by(|a, b| b.total_cmp(a));
    (s.rest.apps > 0 && top.get(CPU_K - 1).is_none_or(|&v| v < QUIET)).then_some(0.0)
}

/// An app's right-click menu. Buttons that would touch a locked app are greyed out and say why.
fn app_menu(ui: &mut Ui, open: bool, now: Option<&App>, held: Held) -> Option<Pick> {
    let why = now.map_or(Some(GONE), blocked);
    let button = |ui: &mut Ui, label: &str, ink: Color32, on: bool| {
        let text = theme::rich(label, Face::Text, 13.0, if on { ink } else { muted() });
        ui.add_enabled(on, egui::Button::new(text)).on_disabled_hover_text(tr(why.unwrap_or(GONE))).clicked()
    };
    let mut pick = None;
    if button(ui, if open { tr("Hide its processes") } else { tr("Show its processes") }, primary(), true) {
        pick = Some(Pick::Toggle);
    }
    if button(ui, tr("Open in Processes"), primary(), true) {
        pick = Some(Pick::List);
    }
    ui.separator();
    if button(ui, if held.frozen { tr("Thaw") } else { tr("Freeze") }, primary(), why.is_none()) {
        pick = Some(Pick::Op(Op::Freeze(!held.frozen)));
    }
    if button(ui, tr("End app"), danger(), why.is_none()) {
        pick = Some(Pick::Op(Op::End));
    }
    pick
}

/// History line on a panel background, newest at the right edge. Broken where there is no number.
pub(crate) fn spark(ui: &Ui, rect: Rect, data: &[f32], scale: f32, ink: Color32) {
    ui.painter().rect_filled(rect, 0.0, panel());
    if scale <= 0.0 {
        return;
    }
    let step = rect.width() / (POINTS - 1) as f32;
    let mut run = Vec::new();
    let flush = |run: &mut Vec<egui::Pos2>| {
        match run.as_slice() {
            [] => {}
            [p] => {
                ui.painter().circle_filled(*p, 1.0, ink);
            }
            _ => {
                ui.painter().add(egui::Shape::line(run.clone(), Stroke::new(1.5, ink)));
            }
        }
        run.clear();
    };
    for (i, &v) in data.iter().enumerate() {
        if v < 0.0 {
            flush(&mut run);
            continue;
        }
        let y = rect.bottom() - 1.0 - (v / scale).min(1.0) * (rect.height() - 2.0);
        run.push(pos2(rect.right() - i as f32 * step, y));
    }
    flush(&mut run);
}

impl Tables {
    /// Sort the Apps table by the resource just clicked in the history column header, heaviest on top.
    pub fn sort_apps(&mut self, res: Res) {
        let key = match res {
            Res::Cpu => AppCol::Cpu,
            Res::Mem => AppCol::Ram,
            Res::Gpu => AppCol::Gpu,
            Res::Disk => AppCol::Disk,
            Res::Net => AppCol::Net,
        };
        self.apps.sort = Sort { key, desc: true };
        self.apps.to_top = true;
    }

    /// The Apps tab inside the area of `ui`. Returns `true` when the user wants to go to the Processes tab.
    pub fn apps(&mut self, ui: &mut Ui, hist: &History, snap: &Snapshot, cursor: Option<u64>) -> bool {
        let live = hist.live().unwrap_or(snap);
        self.query = query::parse(&self.filter);
        self.receive(ui);
        self.apps.expire(ui, live);
        let area = if self.apps.selected.is_some() { ui.max_rect() } else { self.notice(ui) };
        let (list, pane) = split(area, self.apps.selected.is_some());
        let jump = self.app_table(ui, list, hist, snap, cursor);
        if let Some((pane, side)) = pane {
            self.app_pane(ui, pane, side, hist, snap, cursor);
        }
        self.dialog(ui, live);
        let Some(jump) = jump else { return false };
        self.jump(ui.ctx(), snap, jump);
        true
    }

    /// From the Compare tab: select app `key` and bring it into view.
    pub fn show_app(&mut self, ctx: &egui::Context, snap: &Snapshot, key: Str) {
        self.query = query::parse(&self.filter);
        // The filter box is hiding the target: clear it.
        if !build_apps(snap, &self.query, self.apps.sort, &self.apps.open).iter().any(|r| r.app.key == key) {
            self.filter.clear();
        }
        self.apps.selected = Some(key);
        self.apps.reveal = true;
        self.apps.cache = None;
        ctx.memory_mut(|m| m.request_focus(Id::unique("mach-apps-table")));
        ctx.request_repaint();
    }

    fn jump(&mut self, ctx: &egui::Context, snap: &Snapshot, jump: Jump) {
        match jump {
            Jump::Proc(key) => {
                let Some(p) = find(&snap.procs, key) else { return };
                // The filter box is shared: clear it if it hides the target.
                if !self.query.hit_proc(p, &search_name(&snap.apps, &p.app)) {
                    self.filter.clear();
                }
                // Expand whichever ancestor of the target the tree has collapsed.
                let (mut at, mut left) = (p.ppid, snap.procs.len());
                while left > 0
                    && let Ok(i) = snap.procs.binary_search_by_key(&at, |p| p.key.pid)
                    && let Some(up) = snap.procs.get(i)
                {
                    if self.collapsed.remove(&up.key) {
                        self.folds = self.folds.wrapping_add(1);
                    }
                    (at, left) = (up.ppid, left - 1);
                }
                self.selected = Some(key);
                self.reveal = true;
            }
            Jump::All(key) => {
                // By key, exact match: names can match in part, or be identical between two apps.
                self.filter = format!("app={}", query::quote(&key));
                self.selected = None;
            }
        }
        self.query = query::parse(&self.filter);
        // The held order no longer means anything: the mouse was just clicked, so it would stay held if not cleared.
        self.cache = None;
        ctx.memory_mut(|m| m.request_focus(Id::unique("mach-table")));
        ctx.request_repaint();
    }

    fn app_refresh(&mut self, ui: &Ui, body: Rect, snap: &Snapshot, cursor: Option<u64>) {
        let s = &mut self.apps;
        let same_view = s.cache.as_ref().is_some_and(|c| {
            c.cursor == cursor
                && c.filter == self.filter
                && c.sort == s.sort
                && c.opens == s.opens
                && c.lang == lang().code
        });
        let new_data =
            s.cache.as_ref().is_none_or(|c| !Arc::ptr_eq(&c.apps, &snap.apps) || !Arc::ptr_eq(&c.procs, &snap.procs));
        let busy = mouse_busy(ui, body);
        if same_view && !new_data && !(s.stale && !busy) {
            return;
        }
        let built = build_apps(snap, &self.query, s.sort, &s.open);
        if same_view && busy {
            let mut kids: HashMap<Str, Vec<Kid>> = built.iter().map(|r| (r.app.key.clone(), r.kids.clone())).collect();
            merge_held(
                &mut s.rows,
                built,
                |r| r.app.key.clone(),
                |r| {
                    match find_app(&snap.apps, &r.app.key) {
                        Some(a) => (r.app, r.dead) = (a.clone(), false),
                        None => r.dead = true,
                    }
                    let fresh = kids.remove(&r.app.key).unwrap_or_default();
                    merge_held(
                        &mut r.kids,
                        fresh,
                        |k| k.p.key,
                        |k| match find(&snap.procs, k.p.key) {
                            Some(p) => (k.p, k.dead) = (p.clone(), false),
                            None => k.dead = true,
                        },
                    );
                    let alive = r.kids.iter().filter(|k| !k.dead).count();
                    r.hidden = (r.app.n_procs as usize).saturating_sub(alive);
                },
            );
            s.stale = true;
        } else {
            s.rows = built;
            s.stale = false;
        }
        s.flatten();
        s.cache = Some(Seen {
            apps: snap.apps.clone(),
            procs: snap.procs.clone(),
            cursor,
            filter: self.filter.clone(),
            sort: s.sort,
            opens: s.opens,
            lang: lang().code,
        });
    }

    fn app_table(
        &mut self,
        ui: &mut Ui,
        list: Rect,
        hist: &History,
        snap: &Snapshot,
        cursor: Option<u64>,
    ) -> Option<Jump> {
        let live = hist.live().unwrap_or(snap);
        let note = (cursor.is_some() && snap.rest.apps > 0).then(|| {
            trf(
                "Only the heaviest apps were kept for that moment ({kept}). Others: {n}.",
                &[("kept", &theme::count(snap.apps.len() as u64)), ("n", &theme::count(snap.rest.apps.into()))],
            )
        });
        let x = Rangef::new(list.left() + 4.0, list.right() - 8.0);
        let note_h = footnote(ui, list, x, note);
        let cols = layout(&COLS, x, NAME_MIN, Some(self.apps.sort.key));
        let head = Rangef::new(list.top(), list.top() + HEAD);
        header(ui, &cols, head, &mut self.apps.sort);
        self.header_tips(ui, &cols, head, snap);

        let body = Rect::from_min_max(pos2(list.left(), head.max), pos2(list.right(), list.bottom() - note_h));
        self.app_refresh(ui, body, snap, cursor);

        let table_id = Id::unique("mach-apps-table");
        let focus = ui.interact(body, table_id, Sense::click());
        focus.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Table, true, tr("App table")));
        if focus.has_focus() && !self.modal_open() {
            self.app_keys(ui, moves(ui, table_id, body));
        }

        if self.apps.rows.is_empty() {
            let why = if !self.filter.trim().is_empty() {
                tr("No app matches.")
            } else if cursor.is_some() {
                tr("No apps were kept for this moment.")
            } else {
                tr("No apps yet.")
            };
            let g = galley(ui, why, Face::Text, 13.0, muted(), body.width());
            put(ui, pos2(body.center().x, body.top() + 32.0), Align2::CENTER_CENTER, g);
            return None;
        }

        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(body));
        child.set_clip_rect(body.intersect(ui.clip_rect()));
        child.spacing_mut().item_spacing = vec2(0.0, 0.0);
        let mut scroll = egui::ScrollArea::vertical().id_salt("mach-apps").auto_shrink(false);
        let s = &mut self.apps;
        if std::mem::take(&mut s.to_top) {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        if std::mem::take(&mut s.reveal)
            && let Some(i) = s
                .lines
                .iter()
                .position(|l| matches!(*l, Line::App(r) if s.rows.get(r).map(|r| &r.app.key) == s.selected.as_ref()))
        {
            let top = i as f32 * ROW;
            let offset = s.offset.min(top).max(top + ROW - body.height());
            scroll = scroll.vertical_scroll_offset(offset.max(0.0));
        }
        let (mut clicked, mut toggled, mut jump, mut asked) = (None, None, None, None);
        let out = scroll.show_rows(&mut child, ROW, s.lines.len(), |ui, range| {
            if cols.iter().any(|c| c.0.key == AppCol::Trend) {
                let seen = s.lines.get(range.clone()).unwrap_or_default().iter().filter_map(|l| match *l {
                    Line::App(i) => s.rows.get(i).map(|r| r.app.key.clone()),
                    _ => None,
                });
                let seen = seen.collect();
                s.trends(ui.ctx(), hist, snap.seq, seen);
            }
            for &line in s.lines.get(range).unwrap_or_default() {
                let (_, rect) = ui.allocate_space(vec2(ui.available_width(), ROW));
                match line {
                    Line::App(i) => {
                        let Some(row) = s.rows.get(i) else { continue };
                        let a = &row.app;
                        let res = ui.interact(rect, Id::unique(("mach-app", &a.key)), Sense::click());
                        let selected = s.selected.as_ref() == Some(&a.key);
                        // Expectations are about the present, do not put them over rewound numbers.
                        let state = if cursor.is_none() { s.state_of(a) } else { Held::of(a) };
                        res.widget_info(|| {
                            let name = display_name(&a.key, &a.name);
                            let mut label = trf("App {name}", &[("name", &name)]);
                            let extra = state_text(row, state, false).0;
                            if !extra.is_empty() {
                                label = format!("{label}, {extra}");
                            }
                            egui::WidgetInfo::selected(egui::Role::Button, true, selected, label)
                        });
                        if res.clicked() {
                            clicked = Some(a.key.clone());
                        }
                        let lit = res.contains_pointer() || res.context_menu_opened();
                        let paper = row_background(ui, rect, selected, lit);
                        let ram = snap.sys.mem.total;
                        let tips = paint_app(ui, rect, &cols, row, state, ram, paper, s.trend.as_ref());
                        if let Some((_, x)) = cols.iter().find(|c| c.0.key == AppCol::Name) {
                            let open = s.open.contains(&a.key);
                            let c = pos2(x.min + PAD + INDENT / 2.0, rect.center().y);
                            let label = if open { key("Collapse {name}") } else { key("Expand {name}") };
                            let label = trf(label, &[("name", &display_name(&a.key, &a.name))]);
                            if triangle(ui, c, Id::unique(("mach-open", &a.key)), open, &label) {
                                toggled = Some(a.key.clone());
                            }
                        }
                        res.context_menu(|ui| {
                            menu_title(ui, &display_name(&a.key, &a.name));
                            // The buttons follow the present, even when the table shows the past.
                            let now = find_app(&live.apps, &a.key);
                            match app_menu(ui, s.open.contains(&a.key), now, s.state_of(now.unwrap_or(a))) {
                                Some(Pick::Toggle) => toggled = Some(a.key.clone()),
                                Some(Pick::List) => jump = Some(Jump::All(a.key.clone())),
                                Some(Pick::Op(op)) => asked = now.cloned().map(|a| (a, op)),
                                None => {}
                            }
                        });
                        let hover = res.hover_pos();
                        if let Some(tip) = tips.iter().find(|t| hover.is_some_and(|p| t.0.contains(p.x))) {
                            res.on_hover_text_at_pointer(&tip.1);
                        }
                    }
                    Line::Kid(i, k) => {
                        let Some(kid) = s.rows.get(i).and_then(|r| r.kids.get(k)) else { continue };
                        let res = ui.interact(rect, Id::unique(("mach-child", kid.p.key)), Sense::click());
                        res.widget_info(|| {
                            let label = format!("{} ({})", kid.p.name, kid.p.key.pid);
                            egui::WidgetInfo::labeled(egui::Role::Button, true, label)
                        });
                        if res.clicked() && !kid.dead {
                            jump = Some(Jump::Proc(kid.p.key));
                        }
                        let paper = row_background(ui, rect, false, res.contains_pointer());
                        paint_kid(ui, rect, &cols, kid, snap.sys.mem.total, paper);
                    }
                    Line::More(i) => {
                        let Some(row) = s.rows.get(i) else { continue };
                        let res = ui.interact(rect, Id::unique(("mach-more", &row.app.key)), Sense::click());
                        let n = row.hidden as u64;
                        let text = trn(n, key("and 1 more process"), key("and {n} more processes"), &[]);
                        res.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &text));
                        if res.clicked() {
                            jump = Some(Jump::All(row.app.key.clone()));
                        }
                        row_background(ui, rect, false, res.contains_pointer());
                        if let Some((_, x)) = cols.iter().find(|c| c.0.key == AppCol::Name) {
                            vline(ui, x.min + PAD + INDENT / 2.0, rect.y_range());
                            let left = name_x(*x) + INDENT;
                            let end = cols.iter().find(|c| c.0.key == AppCol::Cpu).map_or(x.max, |c| c.1.min);
                            let g = galley(ui, &text, Face::Text, 13.0, accent(), (end - left).max(0.0));
                            cell(ui, Rangef::new(left - PAD, end), rect.center().y, false, g);
                        }
                    }
                }
            }
        });
        s.offset = out.state.clamped_offset().y;

        if let Some(key) = toggled {
            s.toggle(&key);
            ui.ctx().request_repaint();
        } else if let Some(key) = clicked {
            s.selected = (s.selected.as_ref() != Some(&key)).then_some(key);
            ui.memory_mut(|m| m.request_focus(table_id));
            ui.ctx().request_repaint();
        }
        if let Some((a, op)) = asked {
            self.ask_app(ui.ctx(), a, op);
        }
        jump
    }

    /// Column header tooltips for the numbers that do not cover everything.
    fn header_tips(&self, ui: &mut Ui, cols: &[(&Column<AppCol>, Rangef)], y: Rangef, snap: &Snapshot) {
        let cov = &snap.sys.cov;
        for &(c, x) in cols {
            let tip = match c.key {
                AppCol::Disk if cov.io_bytes < 1.0 => trf(
                    "{pct} of disk traffic is credited to apps ({read}/{total} processes can be read).",
                    &[
                        ("pct", &percent(cov.io_bytes)),
                        ("read", &theme::count(cov.io_procs.0.into())),
                        ("total", &theme::count(cov.io_procs.1.into())),
                    ],
                ),
                AppCol::Trend => tr(
                    "Stronger color means busier, the strongest is one full core. The newest sample is on the right.",
                )
                .to_owned(),
                AppCol::Cpu => tr(CPU_NOTE).to_owned(),
                AppCol::Net => trf(
                    "TCP only, without traffic inside this machine. UDP, QUIC and containers are not seen. Seen: {pct} of the bytes on the network cards.",
                    &[("pct", &percent(cov.net_bytes))],
                ),
                // Same condition as the cell that prints a percentage: watts are missing.
                AppCol::Power if snap.apps.iter().any(|a| a.watts.is_none()) => tr(WATT_NOTE).to_owned(),
                AppCol::Power => tr("Estimated from the measured power, split by CPU time.").to_owned(),
                _ => continue,
            };
            let rect = Rect::from_x_y_ranges(x, y);
            ui.interact(rect, Id::unique(("mach-app-tip", c.title)), Sense::hover()).on_hover_text(tip);
        }
    }

    fn app_keys(&mut self, ui: &Ui, step: isize) {
        let s = &mut self.apps;
        if let Some(key) = s.selected.clone()
            && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter))
        {
            s.toggle(&key);
            ui.ctx().request_repaint();
        }
        if step == 0 {
            return;
        }
        let at = s.rows.iter().position(|r| Some(&r.app.key) == s.selected.as_ref());
        let next = match at {
            Some(i) => i.saturating_add_signed(step).min(s.rows.len().saturating_sub(1)),
            None => 0,
        };
        if let Some(r) = s.rows.get(next) {
            s.selected = Some(r.app.key.clone());
            s.reveal = true;
            ui.ctx().request_repaint();
        }
    }

    fn app_pane(&mut self, ui: &mut Ui, pane: Rect, side: bool, hist: &History, snap: &Snapshot, cursor: Option<u64>) {
        let Some(id) = self.apps.selected.clone() else { return };
        let live = hist.live().unwrap_or(snap);
        let (mut ui, closed) = pane_frame(ui, pane, side);
        if closed {
            self.apps.selected = None;
            ui.ctx().request_repaint();
        }
        let ui = &mut ui;
        let (left, width, top) = (pane.left() + 12.0, pane.width() - 24.0, pane.top());

        let now = find_app(&live.apps, &id);
        if let Some(a) = find_app(&snap.apps, &id).or(now) {
            self.apps.last_seen = a.clone();
        }
        if self.apps.last_seen.key != id {
            return;
        }
        let a = self.apps.last_seen.clone();
        let chart_w = if side { width } else { (width * 0.38).clamp(220.0, 320.0) };
        let text_w = if side { width } else { width - chart_w - 16.0 };

        let shown = display_name(&a.key, &a.name);
        let name = galley(ui, &shown, Face::Strong, 15.0, primary(), if side { width - 28.0 } else { text_w * 0.65 });
        let name = put(ui, pos2(left, top + 17.0), Align2::LEFT_CENTER, name);
        let kind = tr(kind_name(a.kind));
        let n = u64::from(a.n_procs);
        let about = trn(n, key("{kind}, 1 process"), key("{kind}, {n} processes"), &[("kind", &kind)]);
        let (at, room) = if side { (pos2(left, top + 38.0), width) } else { beside(name, pane) };
        let about = galley(ui, &about, Face::Text, 13.0, muted(), room);
        put(ui, at, Align2::LEFT_CENTER, about);

        // A few unit lines: past three, the last line says how many are left.
        let shown = if a.units.len() > 3 { 2 } else { a.units.len() };
        let mut units: Vec<String> = a.units.iter().take(shown).map(|u| u.name.to_string()).collect();
        if a.units.len() > shown {
            let n = (a.units.len() - shown) as u64;
            units.push(trn(n, key("and 1 more unit"), key("and {n} more units"), &[]));
        }
        if LINUX && units.is_empty() {
            units.push(tr("Belongs to no systemd unit.").into());
        }
        let held = if cursor.is_none() { self.apps.state_of(&a) } else { Held::of(&a) };
        let psi = |v: f32| if v.is_finite() && v >= 0.0 { theme::pct(v) } else { tr("not measured").into() };
        let io = if a.io_cov == Cov::None { "-".into() } else { theme::bytes(whole(a.io_r + a.io_w)) };
        let waits = known([
            (key("CPU wait"), psi(a.psi[0])),
            (key("RAM wait"), psi(a.psi[1])),
            (key("Disk wait"), psi(a.psi[2])),
            (key("Held back"), theme::pct(a.throttled)),
            (key("CPU limit"), held.limit().unwrap_or_else(|| tr("none").into())),
        ]);
        // All the numbers of the columns that may be dropped when narrow.
        let uses = known([
            (key("Swap"), theme::bytes(a.swap)),
            (key("Disk/s"), io),
            (key("Net/s"), theme::bytes(whole(a.net_rx + a.net_tx))),
            (key("GPU"), if finite(a.gpu) > 0.0 { theme::pct(a.gpu) } else { "0".into() }),
            (key("Power"), power_text(&a)),
        ]);
        // The buttons are always near the top of the pane: in a short window the numbers get cut, not the buttons.
        // On the right, units, buttons, numbers and history stack vertically; below the table the buttons span
        // the width, history goes in the right column, units go last.
        let units_h = units.len() as f32 * 16.0;
        let slot = if side { top + 56.0 + units_h + 8.0 } else { top + 38.0 };
        let stats = self.app_buttons(ui, pos2(left, slot), width, now.cloned(), &live.sys) + 12.0;
        let half = ((text_w - 24.0) / 2.0).min(200.0);
        let end = pairs(ui, pos2(left, stats), half, &waits);
        pairs(ui, pos2(left + half + 24.0, stats), half, &uses);
        let first = if side { top + 56.0 } else { end + 14.0 };
        for (i, u) in units.iter().enumerate() {
            line(ui, pos2(left, first + i as f32 * 16.0), u, muted(), text_w);
        }
        let chart = if side {
            Rect::from_x_y_ranges(left..=left + width, end + 10.0..=(pane.bottom() - 12.0).min(end + 300.0))
        } else {
            Rect::from_x_y_ranges(pane.right() - 12.0 - chart_w..=pane.right() - 12.0, stats..=pane.bottom() - 6.0)
        };
        if chart.height() >= 90.0 {
            self.app_chart(ui, chart, hist, snap);
        }
    }

    fn app_chart(&mut self, ui: &mut Ui, area: Rect, hist: &History, snap: &Snapshot) {
        let s = &mut self.apps;
        let Some(key) = s.selected.clone() else { return };
        let newest = hist.get(0).map_or(0, |h| h.seq);
        if s.chart.as_ref().is_none_or(|c| c.app != key || c.newest != newest || c.at != snap.seq) {
            // ponytail: assumes consecutive seq; with skipped ticks the window is off by exactly that many.
            let back = usize::try_from(newest.saturating_sub(snap.seq)).unwrap_or(0);
            let line = |f: fn(&App) -> f32| {
                let mut out = Vec::new();
                // A gap tick has no measurement: leave the line broken, do not draw it as 0.
                let of = |s: &Snapshot| {
                    let app = find_app(&s.apps, &key).filter(|_| !s.gap);
                    app.map_or(-1.0, |a| finite(f(a)).max(0.0))
                };
                hist.series(of, back, POINTS, PER_POINT, &mut out);
                out
            };
            let (cpu, ram) = (line(|a| a.cpu), line(|a| a.mem as f32));
            s.chart = Some(Chart { app: key, newest, at: snap.seq, cpu, ram });
        }
        let Some(c) = &s.chart else { return };
        let w = area.width();
        let peak = |d: &[f32]| d.iter().copied().fold(0.0, f32::max);
        let title = trf("10 minutes to {time}", &[("time", &theme::clock(snap.wall))]);
        let g = galley(ui, &title, Face::Text, 11.0, muted(), w);
        put(ui, pos2(area.right(), area.bottom() - 6.0), Align2::RIGHT_CENTER, g);
        let (cpu, ram) = (peak(&c.cpu), peak(&c.ram));
        // Each line is an 18 high text row then the plot; the last row has the time range.
        let each = (area.height() - 14.0) / 2.0;
        for (i, (name, data, scale, top, res)) in [
            // CPU has a minimum scale of one core, or a few percent would look like a peak.
            (tr("CPU"), &c.cpu, cpu.max(100.0), theme::pct(cpu), Res::Cpu),
            (tr("RAM"), &c.ram, ram, theme::bytes(ram as u64), Res::Mem),
        ]
        .into_iter()
        .enumerate()
        {
            let y = area.top() + i as f32 * each;
            let g = galley(ui, name, Face::Text, 12.0, primary(), w);
            put(ui, pos2(area.left(), y + 8.0), Align2::LEFT_CENTER, g);
            let g = galley(ui, &trf("peak {top}", &[("top", &top)]), Face::Text, 11.0, muted(), w - 40.0);
            put(ui, pos2(area.right(), y + 8.0), Align2::RIGHT_CENTER, g);
            let plot = Rect::from_min_size(pos2(area.left(), y + 18.0), vec2(w, each - 24.0));
            spark(ui, plot, data, scale, theme::hue(res));
        }
    }

    /// `at`: left edge of the message line; the button row is below it. Returns the bottom of the button row.
    fn app_buttons(&mut self, ui: &mut Ui, at: egui::Pos2, width: f32, now: Option<App>, sys: &Sys) -> f32 {
        let why = now.as_ref().and_then(blocked);
        match (&self.message, why) {
            (None, Some(why)) => {
                line(ui, at, tr(why), muted(), width);
            }
            (None, None) => {
                // It sits right above the limit buttons and says why they are core counts instead of percentages.
                if let Some(name) = sys.sched_ext.as_ref().filter(|_| now.is_some()) {
                    let text = trf("Limits are in cores: {name} can ignore percentages", &[("name", name)]);
                    line(ui, at, &text, muted(), width);
                }
            }
            _ => self.message_line(ui, at.x, at.y, width),
        }
        let mut row = button_row(ui, at + vec2(0.0, 11.0), width);
        let on = now.is_some() && why.is_none();
        let held = now.as_ref().map_or(Held::default(), |a| self.apps.state_of(a));
        // Mach was opened in a terminal that is being limited: all buttons are locked except the one removing
        // the limit.
        let own = now.as_ref().is_some_and(|a| a.guard == Guard::Own && !a.units.is_empty());
        let free = on || (own && held.limit().is_some());
        let button = |row: &mut Ui, label: &str, ink: Color32, active: bool, on: bool| {
            let ink = match (active, on) {
                (true, _) => canvas(),
                (false, true) => ink,
                (false, false) => muted(),
            };
            let mut b = egui::Button::new(theme::rich(label, Face::Text, 13.0, ink)).selected(active);
            if active {
                b = b.fill(if on { accent() } else { muted() });
            }
            let res = row.add_enabled(on, b);
            res.on_disabled_hover_text(tr(why.unwrap_or(GONE))).clicked()
        };
        let mut op = None;
        // macOS can neither cap an app nor keep it on a few cores.
        let can_limit = measured("CPU limit");
        if can_limit {
            let label = galley(&row, tr("CPU limit"), Face::Text, 13.0, muted(), 80.0);
            row.add(egui::Label::new(label).selectable(false));
        }
        if !can_limit {
        } else if cfg!(windows) || sys.sched_ext.is_some() {
            for n in CORES.into_iter().filter(|n| (*n as usize) < sys.cpu.cores.len()) {
                let label = trn(n.into(), key("1 core"), key("{n} cores"), &[]);
                if button(&mut row, &label, primary(), held.cores == Some(n as u16), on) {
                    op = Some(Op::Cores(n));
                }
            }
        } else {
            for q in QUOTAS {
                let active = held.cores.is_none() && held.quota.is_some_and(|v| (v - q as f32).abs() < 0.5);
                if button(&mut row, &format!("{q}%"), primary(), active, on) {
                    op = Some(Op::Quota(Some(q)));
                }
            }
        }
        if can_limit {
            if button(&mut row, tr("No limit"), primary(), false, free) {
                op = Some(Op::Quota(None));
            }
            row.add_space(12.0);
        }
        if button(&mut row, if held.frozen { tr("Thaw") } else { tr("Freeze") }, primary(), false, on) {
            op = Some(Op::Freeze(!held.frozen));
        }
        if button(&mut row, tr("End app"), danger(), false, on) {
            op = Some(Op::End);
        }
        if now.is_none() {
            let g = galley(&row, tr(GONE), Face::Text, 13.0, muted(), row.available_width());
            row.add(egui::Label::new(g).selectable(false));
        }
        let bottom = row.min_rect().bottom();
        if let (Some(a), Some(op)) = (now, op) {
            self.ask_app(ui.ctx(), a, op);
        }
        bottom
    }

    /// The Delete key. Always asks: a mistaken key press is easier than a click on a labelled button.
    pub fn end_selected(&mut self, ctx: &egui::Context, live: &Snapshot, apps: bool) {
        if !apps {
            if let Some(key) = self.selected {
                self.ask_signal(ctx, live, key, Sig::Term, true);
            }
        } else if let Some(a) = self.apps.free_app(live) {
            self.ask_app(ctx, a, Op::End);
        }
    }

    /// Do something to an app, asking first if needed.
    fn ask_app(&mut self, ctx: &egui::Context, a: App, op: Op) {
        // End always asks; freeze asks when there are windows that would stop, or when one click touches several units.
        let ask = match op {
            Op::End => Some(false),
            Op::Freeze(true) if a.kind == AppKind::Desktop || a.units.len() > 1 => Some(true),
            _ => None,
        };
        match ask {
            Some(freeze) => {
                let target = Target::App { key: a.key.clone(), name: a.name.to_string(), freeze };
                self.confirm = Some(Confirm { target, fresh: true });
                ctx.request_repaint();
            }
            None => self.app_action(ctx, a, op),
        }
    }

    pub(super) fn confirmed_app(&mut self, ctx: &egui::Context, live: &Snapshot, key: &str, name: &str, freeze: bool) {
        match find_app(&live.apps, key) {
            Some(a) => self.app_action(ctx, a.clone(), if freeze { Op::Freeze(true) } else { Op::End }),
            None => self.run_missing(ctx, &display_name(key, name)),
        }
    }

    fn run_missing(&mut self, ctx: &egui::Context, name: &str) {
        let since = ctx.input(|i| i.time);
        self.message = Some(Message { msg: gone(name), error: None, since });
    }

    fn app_action(&mut self, ctx: &egui::Context, a: App, op: Op) {
        let id = a.key.clone();
        let name = Arg::Text(display_name(&a.key, &a.name).into());
        let count = match op {
            Op::Quota(Some(q)) => Some(("q", q)),
            Op::Cores(n) => Some(("n", n)),
            _ => None,
        };
        let (what, done, want, action) = match op {
            Op::Quota(Some(q)) => (
                key("limit {name} to {q}% CPU"),
                key("Limited {name} to {q}% CPU."),
                Some(Want::Quota(Some(q))),
                Action::Quota(a, Some(q)),
            ),
            Op::Cores(n) => (
                if n == 1 { key("limit {name} to 1 core") } else { key("limit {name} to {n} cores") },
                if n == 1 { key("Limited {name} to 1 core.") } else { key("Limited {name} to {n} cores.") },
                Some(Want::Cores(n)),
                Action::Cores(a, n),
            ),
            Op::Quota(None) => (
                key("remove the CPU limit of {name}"),
                key("Removed the CPU limit of {name}."),
                Some(Want::Quota(None)),
                Action::Quota(a, None),
            ),
            Op::Freeze(true) => {
                (key("freeze {name}"), key("Froze {name}."), Some(Want::Frozen(true)), Action::Freeze(a, true))
            }
            Op::Freeze(false) => {
                (key("thaw {name}"), key("Thawed {name}."), Some(Want::Frozen(false)), Action::Freeze(a, false))
            }
            Op::End if !LINUX => (key("end {name}"), key("Asked {name} to quit."), None, Action::End(a)),
            Op::End => (key("end {name}"), key("Ended {name}."), None, Action::End(a)),
        };
        let msg = |k| {
            let m = Msg::new(k).with("name", name.clone());
            match count {
                Some((k, n)) => m.with(k, Arg::Count(n.into())),
                None => m,
            }
        };
        self.run(ctx, msg(what), msg(done), action, want.map(|w| (id, w)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_titles_fit_with_their_arrow() {
        super::super::heads_fit(&COLS);
    }
    use crate::model::Unit;

    fn app(key: &str, cpu: f32) -> App {
        App { key: key.into(), name: key.into(), cpu, ..App::default() }
    }

    #[test]
    fn columns_drop_but_name_cpu_ram_stay() {
        let keys = |w: f32| -> Vec<AppCol> {
            layout(&COLS, Rangef::new(0.0, w), NAME_MIN, None).iter().map(|c| c.0.key).collect()
        };
        // A 1440 window with the details pane open still has every column.
        assert_eq!(keys(1440.0 - SIDE_W - 12.0).len(), COLS.len());
        // Width of the table part in a 1440 window: only the Kind column is dropped.
        let mid = keys(808.0);
        assert!(!mid.contains(&AppCol::Kind) && mid.len() == COLS.len() - 1, "{mid:?}");
        let mid = keys(788.0);
        assert!(!mid.contains(&AppCol::Swap) && mid.contains(&AppCol::Trend), "{mid:?}");
        let least = [AppCol::Name, AppCol::Procs, AppCol::Trend, AppCol::Cpu, AppCol::Ram, AppCol::Net];
        assert_eq!(keys(628.0), least);
        assert_eq!(keys(200.0), [AppCol::Name, AppCol::Cpu, AppCol::Ram]);
        // Wide window: the name stops at a readable width, the CPU strip gets the rest, and the columns still fill it.
        let wide = layout(&COLS, Rangef::new(0.0, 1900.0), NAME_MIN, None);
        assert_eq!(wide[0].1.span(), FLEX_MAX);
        assert!(wide.iter().any(|(c, x)| c.plain && x.span() > 600.0));
        assert!((wide.last().unwrap().1.max - 1900.0).abs() < 0.1);
    }

    #[test]
    fn cpu_trend_does_not_guess_for_absent_apps() {
        let snap = |cpu: f32, cut: u32| {
            let apps: Vec<App> =
                (0..32).map(|i| App { cpu: if i < 20 { cpu } else { 0.0 }, ..App::default() }).collect();
            let rest = crate::model::Rest { apps: cut, ..Default::default() };
            Snapshot { apps: apps.into(), rest, ..Snapshot::default() }
        };
        assert_eq!(cpu_if_absent(&snap(1.0, 200)), Some(0.0), "app 12 is at only 1%, so the cut apps are light too");
        assert_eq!(cpu_if_absent(&snap(60.0, 8)), None, "the cut apps may also be using 60%");
        assert_eq!(cpu_if_absent(&snap(1.0, 0)), None, "absent from a full snapshot means not running yet");
    }

    #[test]
    fn power_in_watts_or_percent() {
        let a = App { power_share: 0.25, watts: Some(3.21), ..App::default() };
        assert_eq!(power_text(&a), "3.2 W");
        assert_eq!(power_text(&App { watts: Some(42.4), ..a.clone() }), "42 W");
        assert_eq!(power_text(&App { watts: None, ..a.clone() }), "25%");
        assert_eq!(power_text(&App { watts: Some(f32::NAN), ..a }), "25%");
    }

    #[test]
    fn lock_reason_follows_guard() {
        let free = App { units: Arc::from([Unit::default()]), ..App::default() };
        assert_eq!(blocked(&free), None);
        assert_eq!(blocked(&App::default()), Some(NO_UNIT));
        for (guard, why) in [
            (Guard::Own, "mach is running here"),
            (Guard::Session, "Part of your desktop session, touching it may kill your screen"),
            (Guard::NoPerm, "Needs root"),
        ] {
            assert_eq!(blocked(&App { guard, ..free.clone() }), Some(why));
        }
    }

    #[test]
    fn open_row_keeps_the_12_heaviest_processes() {
        let procs: Vec<Proc> = (1..=20)
            .map(|pid| Proc {
                key: ProcKey { pid, start: 1 },
                app: "a".into(),
                cpu: pid as f32,
                mem: 100 - pid as u64,
                ..Proc::default()
            })
            .collect();
        let apps = vec![App { n_procs: 54, ..app("a", 9.0) }, app("b", 1.0)];
        let snap = Snapshot { procs: procs.into(), apps: apps.into(), ..Snapshot::default() };
        let open = HashSet::from([Str::from("a")]);
        let q = query::parse("");
        let pids = |r: &AppRow| r.kids.iter().map(|k| k.p.key.pid).collect::<Vec<_>>();
        let rows = build_apps(&snap, &q, Sort { key: AppCol::Cpu, desc: true }, &open);
        assert_eq!(pids(&rows[0]), (9..=20).rev().collect::<Vec<_>>());
        assert_eq!((rows[0].hidden, rows[1].kids.len()), (42, 0));
        // Sorting by RAM, even ascending, still takes the 12 that hold the most.
        let rows = build_apps(&snap, &q, Sort { key: AppCol::Ram, desc: false }, &open);
        assert_eq!(pids(&rows[0]), (1..=12).collect::<Vec<_>>());
    }

    #[test]
    fn quota_ignored_only_when_clearly_over_and_not_held_back() {
        let a = |cpu, quota, throttled, units: usize| App {
            cpu,
            quota,
            throttled,
            units: vec![Unit::default(); units].into(),
            ..App::default()
        };
        assert!(quota_ignored(&a(99.0, Some(50.0), 0.0, 1)));
        // Threshold 50 × 1.25 + 5 = 67.5.
        assert!(!quota_ignored(&a(67.5, Some(50.0), 0.0, 1)));
        assert!(quota_ignored(&a(67.6, Some(50.0), 0.0, 1)));
        assert!(!quota_ignored(&a(99.0, Some(50.0), 1.0, 1)), "being throttled means the limit works");
        assert!(!quota_ignored(&a(99.0, None, 0.0, 1)));
        // Two units, 50% each.
        assert!(!quota_ignored(&a(99.0, Some(50.0), 0.0, 2)));
        assert!(quota_ignored(&a(131.0, Some(50.0), 0.0, 2)));
    }

    #[test]
    fn last_limit_wins_and_no_limit_clears_both() {
        let mut s = State::default();
        let a = App { quota: Some(50.0), ..app("a", 1.0) };
        s.expect(a.key.clone(), Want::Cores(2), 0.0);
        assert_eq!(s.state_of(&a).limit().as_deref(), Some("2 cores"));
        s.expect(a.key.clone(), Want::Frozen(true), 0.0);
        s.expect(a.key.clone(), Want::Quota(None), 0.0);
        assert_eq!(s.wants.len(), 2, "the old limit must give way, the freeze must not");
        assert_eq!(s.state_of(&a), Held { frozen: true, ..Held::default() });
        // One of the two still being set does not count as the limit removed.
        assert!(!Want::Quota(None).met(&App { cores: Some(1), ..App::default() }));
        assert!(!Want::Quota(None).met(&a) && Want::Quota(None).met(&App::default()));
    }

    #[test]
    fn sched_note_and_ignored_limit_show() {
        use crate::theme::testkit::harness;
        use egui_kittest::kittest::Queryable;
        let mut hist = crate::fake::fake(900);
        let mut snap = hist.live().unwrap().clone();
        let mut apps = snap.apps.to_vec();
        let i = apps.iter().position(|a| blocked(a).is_none()).unwrap();
        (apps[i].cpu, apps[i].quota, apps[i].throttled) = (398.0, Some(50.0), 0.0);
        let key = apps[i].key.clone();
        snap.apps = apps.into();
        snap.sys.sched_ext = Some("bpfland".into());
        snap.seq += 1;
        hist.push(snap);
        let mut tables = Tables::default();
        tables.apps.selected = Some(key);
        let mut t = harness([1100.0, 600.0], 1.0).build_ui(|ui| {
            tables.apps(ui, &hist, hist.live().unwrap(), None);
        });
        t.run();
        t.get_by_label("Limits are in cores: bpfland can ignore percentages");
        for label in ["1 core", "2 cores", "4 cores", "No limit"] {
            t.get_by_label(label);
        }
        assert!(t.query_by_label("25%").is_none());
        t.get_by_label_contains("50% limit ignored");
    }
}
