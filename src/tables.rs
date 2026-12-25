//! The Processes table, the details pane and the confirm box. Contract: docs/PLAN.md section 3.3, 5, 7.4.
//! Column headers, sorting and row background are generic over the column key `K` so the Apps table can reuse them.

use crate::act::{self, Action, Sig};
use crate::apps::display_name;
use crate::i18n::{Arg, Msg, key, lang, tr, trf};
use crate::model::{App, AppKind, Detail, Guard, LINUX, Proc, ProcKey, Snapshot, Str, measured};
use crate::query::{self, Query};
use crate::theme::{self, Face, Res, accent, canvas, danger, muted, panel, primary, rule};
use crate::ui::{galley, hline, put, vline};
use eframe::egui::{self, Align2, Color32, Id, Key, Modifiers, Rangef, Rect, Sense, Stroke, Ui, pos2, vec2};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, mpsc};
use std::time::Duration;

mod apptab;
pub(crate) use apptab::{PER_POINT, POINTS, spark};

const ROW: f32 = 24.0;
const HEAD: f32 = 28.0;
/// The details pane when below the table, and when on the right.
const DETAIL_H: f32 = 220.0;
const SIDE_W: f32 = 400.0;
/// From this size the pane goes on the right: the table keeps its row count and the columns still have room.
const SIDE_FROM: egui::Vec2 = vec2(1100.0, 400.0);
const PAD: f32 = 4.0;
/// Minimum width kept for the flexible column before other columns must be dropped.
const FLEX_MIN: f32 = 180.0;
const INDENT: f32 = 14.0;
/// No further indent below this depth, so the name keeps some room.
const DEPTH_MAX: usize = 10;
/// Rows are not reordered if the mouse moved within this long.
const STILL_AFTER: f32 = 1.0;
const MSG_SECS: f64 = 6.0;

fn filter_id() -> Id {
    Id::unique("mach-filter")
}

// ---- Shared between the tables ----

pub struct Column<K> {
    pub key: K,
    pub title: &'static str,
    /// 0: flexible column, takes what is left.
    pub width: f32,
    /// When narrow, the column with the largest number is dropped first. 0: never dropped.
    pub drop: u8,
    pub right: bool,
    /// Whether the first click sorts descending (measurements) or ascending (text, ids).
    pub desc_first: bool,
    /// A column that draws a picture and has no order to sort by.
    pub plain: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Sort<K> {
    pub key: K,
    pub desc: bool,
}

/// A name column this wide is enough to read; spare room goes to the drawing column if the table has one.
const FLEX_MAX: f32 = 340.0;

/// Pick the columns that fit `x` and share out the room; the flexible column gets at least `flex_min`. Column `sorted`
/// is not dropped: a row order with no visible number to explain it looks like a shuffled table.
pub fn layout<K: PartialEq>(
    cols: &[Column<K>],
    x: Rangef,
    flex_min: f32,
    sorted: Option<K>,
) -> Vec<(&Column<K>, Rangef)> {
    // "User" is also the title of a CPU number on the Machine tab, which only Linux has. The owner is known everywhere.
    let mut shown: Vec<&Column<K>> = cols.iter().filter(|c| c.title == "User" || measured(c.title)).collect();
    let fixed = |s: &[&Column<K>]| s.iter().map(|c| c.width).sum::<f32>();
    while fixed(&shown) + flex_min > x.span() {
        let can = |c: &Column<K>| c.drop > 0 && sorted.as_ref() != Some(&c.key);
        let worst = shown.iter().enumerate().filter(|(_, c)| can(c)).max_by_key(|(_, c)| c.drop);
        let Some((i, _)) = worst else { break };
        shown.remove(i);
    }
    let mut flex = (x.span() - fixed(&shown)).max(0.0);
    let spare = if shown.iter().any(|c| c.plain) { (flex - FLEX_MAX).max(0.0) } else { 0.0 };
    flex -= spare;
    let mut left = x.min;
    shown
        .into_iter()
        .map(|c| {
            let w = if c.width == 0.0 { flex } else { c.width + if c.plain { spare } else { 0.0 } };
            let r = Rangef::new(left, left + w);
            left += w;
            (c, r)
        })
        .collect()
}

/// The row of column names. Click to sort, click again to reverse. Returns `true` when the order changes.
pub fn header<K: Copy + PartialEq>(ui: &mut Ui, cols: &[(&Column<K>, Rangef)], y: Rangef, sort: &mut Sort<K>) -> bool {
    let mut changed = false;
    for (c, x) in cols {
        let rect = Rect::from_x_y_ranges(*x, y);
        let name = tr(c.title);
        if c.plain {
            cell(ui, *x, rect.center().y, c.right, galley(ui, name, Face::Text, 12.0, muted(), x.span()));
            continue;
        }
        let res = ui.interact(rect, Id::unique(("mach-head", c.title)), Sense::click());
        res.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, true, trf("Sort by {column}", &[("column", &name)]))
        });
        if res.clicked() {
            let desc = if sort.key == c.key { !sort.desc } else { c.desc_first };
            *sort = Sort { key: c.key, desc };
            changed = true;
        }
        let on = sort.key == c.key;
        let title = match (on, sort.desc) {
            (false, _) => name.to_owned(),
            (true, true) => format!("{name} ↓"),
            (true, false) => format!("{name} ↑"),
        };
        let face = if on { Face::Strong } else { Face::Text };
        let color = if on || res.hovered() { primary() } else { muted() };
        let text = galley(ui, &title, face, 12.0, color, x.span());
        cell(ui, *x, rect.center().y, c.right, text);
    }
    hline(ui, Rangef::new(cols.first().map_or(0.0, |c| c.1.min), cols.last().map_or(0.0, |c| c.1.max)), y.max - 1.0);
    changed
}

/// Paint one text cell, right or left aligned in the column.
pub fn cell(ui: &Ui, x: Rangef, mid: f32, right: bool, text: Arc<egui::Galley>) {
    let (align, at) = if right { (Align2::RIGHT_CENTER, x.max - PAD) } else { (Align2::LEFT_CENTER, x.min + PAD) };
    let rect = align.anchor_size(pos2(at, mid), text.size());
    ui.painter().galley(rect.min, text, primary());
}

/// Row background. Returns its color so number cells can blend onto it. The selected row only gets a light tint and an
/// accent bar at the left edge, so text color and cell colors read like on any other row.
pub fn row_background(ui: &Ui, rect: Rect, selected: bool, hovered: bool) -> Color32 {
    let paper = match (selected, hovered) {
        (true, _) => theme::picked(),
        (_, true) => panel(),
        _ => return canvas(),
    };
    ui.painter().rect_filled(rect, 0.0, paper);
    if selected {
        ui.painter().rect_filled(rect.with_max_x(rect.left() + 3.0), 0.0, accent());
    }
    paper
}

/// Right-aligned number cell, background strength from the resource's `level` (0..1).
/// Zero is left blank: every table is full of apps that are asleep, and dozens of zeros hide
/// the few numbers worth seeing. Unreadable shows a dash, see `dash_mark`.
fn heat(ui: &Ui, row: Rect, x: Rangef, text: &str, paper: Color32, level: Option<(Res, f32)>, ink: Color32) {
    if !text.contains(|c: char| ('1'..='9').contains(&c)) {
        return;
    }
    if let Some((res, v)) = level.filter(|l| l.1 > 0.0) {
        let area = Rect::from_x_y_ranges(x.min + 1.0..=x.max - 1.0, row.top() + 1.0..=row.bottom() - 1.0);
        ui.painter().rect_filled(area, 3.0, theme::tint(paper, res, v));
    }
    let g = ui.painter().layout_job(figure(text, ink));
    cell(ui, x, row.center().y, true, g);
}

/// Number at size 13, unit smaller. A size unit always takes three characters so the numbers line up.
fn figure(text: &str, ink: Color32) -> egui::text::LayoutJob {
    let at = text.find([' ', '%']).unwrap_or(text.len());
    let (number, unit) = text.split_at(at);
    let mut job = theme::job(number, Face::Num, 13.0, ink);
    let unit = if unit.ends_with('B') { format!("{unit:<4}") } else { unit.to_owned() };
    if let Some(s) = theme::job(&unit, Face::Num, 11.0, ink).sections.first().filter(|_| !unit.is_empty()) {
        job.append(&unit, 0.0, s.format.clone());
    }
    job
}

/// What counts as full for each resource, for filling cells: one core, a quarter of RAM, 100 MiB/s disk, 10 MiB/s net.
fn cpu_level(cpu: f32) -> Option<(Res, f32)> {
    Some((Res::Cpu, finite(cpu) / 100.0))
}

fn mem_level(mem: u64, total: u64) -> Option<(Res, f32)> {
    Some((Res::Mem, mem as f32 * 4.0 / total.max(1) as f32))
}

fn disk_level(rate: f32) -> Option<(Res, f32)> {
    Some((Res::Disk, finite(rate) / (100u32 << 20) as f32))
}

fn net_level(rate: f32) -> Option<(Res, f32)> {
    Some((Res::Net, finite(rate) / (10u32 << 20) as f32))
}

fn gpu_level(gpu: f32) -> Option<(Res, f32)> {
    Some((Res::Gpu, finite(gpu) / 100.0))
}

/// CPU percentage in a cell. From ten cores up, the thousands separator is dropped to fit the column.
fn cpu_text(cpu: f32) -> String {
    if finite(cpu) >= 999.5 { format!("{:.0}%", finite(cpu)) } else { theme::pct(cpu) }
}

/// Split the tab area between the table and the details pane. `true`: the pane is on the right.
fn split(area: Rect, open: bool) -> (Rect, Option<(Rect, bool)>) {
    if !open {
        return (area, None);
    }
    if area.width() >= SIDE_FROM.x && area.height() >= SIDE_FROM.y {
        let x = area.right() - SIDE_W;
        return (area.with_max_x(x), Some((area.with_min_x(x), true)));
    }
    // The table keeps at least three rows, the pane at least the name part and two button rows.
    let y = area.bottom() - DETAIL_H.min((area.height() - HEAD - 3.0 * ROW).max(112.0)).min(area.height());
    (area.with_max_y(y), Some((area.with_min_y(y), false)))
}

/// Background, divider and close button of the details pane.
/// Returns the inner area; `true` when close was just clicked.
fn pane_frame(ui: &mut Ui, pane: Rect, side: bool) -> (Ui, bool) {
    ui.painter().rect_filled(pane, 0.0, canvas());
    if side {
        vline(ui, pane.left(), pane.y_range());
    } else {
        hline(ui, pane.x_range(), pane.top());
    }
    let mut ui = ui.new_child(egui::UiBuilder::new().max_rect(pane));
    ui.set_clip_rect(pane.intersect(ui.clip_rect()));
    let res = cross(&mut ui, pos2(pane.right() - 18.0, pane.top() + 17.0), "mach-pane-close", tr("Close details"));
    let closed = res.on_hover_text(trf("Key {key}. Press ? to see all shortcuts.", &[("key", &"Esc")])).clicked();
    (ui, closed)
}

/// A × button to close or clear.
fn cross(ui: &mut Ui, c: egui::Pos2, id: &str, label: &str) -> egui::Response {
    let rect = Rect::from_center_size(c, vec2(22.0, 22.0));
    let res = ui.interact(rect, Id::unique(id), Sense::click());
    res.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    let lit = res.hovered() || res.has_focus();
    if lit {
        ui.painter().rect_filled(rect, theme::ROUND, theme::picked());
    }
    let line = Stroke::new(1.5, if lit { primary() } else { muted() });
    for d in [vec2(4.0, 4.0), vec2(4.0, -4.0)] {
        ui.painter().line_segment([c - d, c + d], line);
    }
    res
}

/// Name and number pairs, one per line. Returns the bottom edge.
/// The numbers this system tells, with their titles in the language in use.
pub fn known<const N: usize>(list: [(&'static str, String); N]) -> Vec<(&'static str, String)> {
    list.into_iter().filter(|(k, _)| measured(k)).map(|(k, v)| (tr(k), v)).collect()
}

fn pairs(ui: &mut Ui, at: egui::Pos2, width: f32, list: &[(&str, String)]) -> f32 {
    for (i, (k, v)) in list.iter().enumerate() {
        let y = at.y + 9.0 + i as f32 * 18.0;
        let g = galley(ui, k, Face::Text, 13.0, muted(), width);
        let end = put(ui, pos2(at.x, y), Align2::LEFT_CENTER, g).right();
        let g = galley(ui, v, Face::Num, 13.0, primary(), at.x + width - end - 8.0);
        put(ui, pos2(at.x + width, y), Align2::RIGHT_CENTER, g);
    }
    at.y + list.len() as f32 * 18.0
}

/// The mouse just moved over the table, or a right-click menu is open by a row: reordering now causes misclicks.
fn mouse_busy(ui: &Ui, body: Rect) -> bool {
    egui::Popup::is_any_open(ui.ctx())
        || ui.input(|i| {
            i.pointer.hover_pos().is_some_and(|p| body.contains(p))
                && i.pointer.time_since_last_movement() < STILL_AFTER
        })
}

/// Keep every row in place, `update` changes the numbers in place; new rows go to the bottom.
fn merge_held<R, K: std::hash::Hash + Eq>(
    rows: &mut Vec<R>,
    built: Vec<R>,
    key: impl Fn(&R) -> K,
    mut update: impl FnMut(&mut R),
) {
    let had: HashSet<K> = rows.iter().map(&key).collect();
    rows.iter_mut().for_each(&mut update);
    rows.extend(built.into_iter().filter(|r| !had.contains(&key(r))));
}

/// Note line below the table. Returns the height it takes at the bottom of `list`.
fn footnote(ui: &mut Ui, list: Rect, x: Rangef, note: Option<String>) -> f32 {
    let Some(s) = note else { return 0.0 };
    let mut job = theme::job(&s, Face::Text, 13.0, muted());
    job.wrap.max_width = list.width() - 24.0;
    let g = ui.painter().layout_job(job);
    let top = list.bottom() - g.size().y - 10.0;
    hline(ui, x, top);
    put(ui, pos2(list.left() + 8.0, top + 5.0), Align2::LEFT_TOP, g);
    list.bottom() - top
}

/// Expand/collapse triangle. Returns `true` when clicked.
fn triangle(ui: &mut Ui, c: egui::Pos2, id: Id, open: bool, label: &str) -> bool {
    let rect = Rect::from_center_size(c, vec2(INDENT + 2.0, ROW));
    let res = ui.interact(rect, id, Sense::click());
    res.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    let points = if open {
        vec![c + vec2(-4.0, -2.0), c + vec2(4.0, -2.0), c + vec2(0.0, 3.0)]
    } else {
        vec![c + vec2(-2.0, -4.0), c + vec2(3.0, 0.0), c + vec2(-2.0, 4.0)]
    };
    let ink = if res.hovered() { accent() } else { muted() };
    ui.painter().add(egui::Shape::convex_polygon(points, ink, Stroke::NONE));
    res.clicked()
}

/// A dash in place of a number that cannot be read.
fn dash_mark(ui: &Ui, x: Rangef, mid: f32, color: Color32) {
    let at = Rect::from_center_size(pos2(x.max - PAD - 5.0, mid), vec2(10.0, 1.5));
    ui.painter().rect_filled(at, 0.0, color);
}

/// A rate below 1 B/s or a broken one is 0.
fn whole(v: f32) -> u64 {
    if v.is_finite() && v >= 1.0 { v as u64 } else { 0 }
}

// ---- Process table ----

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Col {
    Pid,
    Name,
    User,
    Cpu,
    Ram,
    Disk,
    Net,
    Gpu,
    Threads,
    Nice,
    State,
}

const fn col(key: Col, title: &'static str, width: f32, drop: u8, right: bool, desc_first: bool) -> Column<Col> {
    Column { key, title, width, drop, right, desc_first, plain: false }
}

const COLS: [Column<Col>; 11] = [
    col(Col::Pid, key("PID"), 64.0, 1, true, false),
    col(Col::Name, key("Name"), 0.0, 0, false, false),
    col(Col::User, key("User"), 77.0, 3, false, false),
    col(Col::Cpu, key("CPU"), 60.0, 0, true, true),
    col(Col::Ram, key("RAM"), 72.0, 0, true, true),
    col(Col::Disk, key("Disk/s"), 78.0, 7, true, true),
    col(Col::Net, key("Net/s"), 78.0, 2, true, true),
    col(Col::Gpu, key("GPU"), 46.0, 8, true, true),
    col(Col::Threads, key("Threads"), 60.0, 4, true, true),
    col(Col::Nice, key("Nice"), 44.0, 5, true, true),
    col(Col::State, key("State"), 72.0, 6, false, false),
];

fn state_name(s: u8) -> &'static str {
    match s {
        b'R' => key("running"),
        b'S' => key("sleeping"),
        b'D' => key("disk wait"),
        b'T' | b't' => key("stopped"),
        b'Z' => key("zombie"),
        b'I' => key("idle"),
        _ => "-",
    }
}

fn finite(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

/// Unreadable sorts below even 0.
fn io_sum(p: &Proc) -> f32 {
    if p.io_ok { finite(p.io_r + p.io_w) } else { -1.0 }
}

fn net_sum(p: &Proc) -> f32 {
    if p.net_ok { finite(p.net_rx + p.net_tx) } else { -1.0 }
}

fn lower(s: &str) -> impl Iterator<Item = char> + '_ {
    s.chars().flat_map(char::to_lowercase)
}

/// On a tie the smaller pid comes first, in either direction, so the order does not jump between ticks.
fn order(a: &Proc, b: &Proc, sort: Sort<Col>) -> Ordering {
    let o = match sort.key {
        Col::Pid => a.key.pid.cmp(&b.key.pid),
        Col::Name => lower(&a.name).cmp(lower(&b.name)),
        Col::User => lower(&a.user).cmp(lower(&b.user)),
        Col::Cpu => finite(a.cpu).total_cmp(&finite(b.cpu)),
        Col::Ram => a.mem.cmp(&b.mem),
        Col::Disk => io_sum(a).total_cmp(&io_sum(b)),
        Col::Net => net_sum(a).total_cmp(&net_sum(b)),
        Col::Gpu => finite(a.gpu).total_cmp(&finite(b.gpu)),
        Col::Threads => a.threads.cmp(&b.threads),
        Col::Nice => a.nice.cmp(&b.nice),
        Col::State => a.state.cmp(&b.state),
    };
    (if sort.desc { o.reverse() } else { o }).then(a.key.pid.cmp(&b.key.pid))
}

/// The app name on screen; empty when it cannot be looked up.
fn app_name<'a>(apps: &'a [App], key: &str) -> Cow<'a, str> {
    apptab::find_app(apps, key).map_or(Cow::Borrowed(""), |a| display_name(&a.key, &a.name))
}

/// The string the filter box matches: the name on screen, plus the stored (English) name when the two differ.
fn search_name<'a>(apps: &'a [App], key: &str) -> Cow<'a, str> {
    match apptab::find_app(apps, key) {
        None => Cow::Borrowed(""),
        Some(a) => match display_name(&a.key, &a.name) {
            shown if shown == *a.name => shown,
            shown => format!("{shown}\n{}", a.name).into(),
        },
    }
}

/// Both the live snapshot and the trimmed one are sorted by pid.
fn find(procs: &[Proc], key: ProcKey) -> Option<&Proc> {
    let i = procs.binary_search_by_key(&key.pid, |p| p.key.pid).ok()?;
    procs.get(i).filter(|p| p.key == key)
}

#[derive(Clone, Default)]
struct Row {
    p: Proc,
    depth: usize,
    /// Bit `l`: the ancestor at depth `l` has siblings further down, so a vertical line must pass through.
    guides: u64,
    last: bool,
    kids: bool,
    open: bool,
    /// An ancestor kept while filtering that does not match itself.
    dim: bool,
    /// Disappeared while the order was being held.
    dead: bool,
}

/// The filtered, sorted and (if `tree`) tree-arranged list.
fn build(
    procs: &[Proc],
    apps: &[App],
    q: &Query,
    sort: Sort<Col>,
    tree: bool,
    collapsed: &HashSet<ProcKey>,
    filtering: bool,
) -> Vec<Row> {
    let mut sorted: Vec<usize> = (0..procs.len()).collect();
    sorted.sort_unstable_by(|&a, &b| order(&procs[a], &procs[b], sort));
    let hit: Vec<bool> = procs.iter().map(|p| q.hit_proc(p, &search_name(apps, &p.app))).collect();
    if !tree {
        return sorted.into_iter().filter(|&i| hit[i]).map(|i| Row { p: procs[i].clone(), ..Row::default() }).collect();
    }

    let by_pid: HashMap<i32, usize> = procs.iter().enumerate().map(|(i, p)| (p.key.pid, i)).collect();
    let parent: Vec<Option<usize>> =
        procs.iter().enumerate().map(|(i, p)| by_pid.get(&p.ppid).copied().filter(|&j| j != i)).collect();
    // Keep matching rows and all their ancestors; stopping at a kept row also ends ppid loops.
    let mut keep = hit.clone();
    for i in (0..procs.len()).filter(|&i| hit[i]) {
        let mut at = parent[i];
        while let Some(j) = at.filter(|&j| !keep[j]) {
            keep[j] = true;
            at = parent[j];
        }
    }
    let mut kids: Vec<Vec<usize>> = vec![Vec::new(); procs.len()];
    let mut roots = Vec::new();
    for &i in sorted.iter().filter(|&&i| keep[i]) {
        match parent[i] {
            Some(j) => kids[j].push(i),
            None => roots.push(i),
        }
    }
    // A group whose ppids form a loop is unreachable from any root: open the loop at one of its members.
    let mut reach = vec![false; procs.len()];
    let mark = |from: usize, reach: &mut Vec<bool>| {
        let mut stack = vec![from];
        while let Some(i) = stack.pop() {
            if !std::mem::replace(&mut reach[i], true) {
                stack.extend_from_slice(&kids[i]);
            }
        }
    };
    for &r in &roots {
        mark(r, &mut reach);
    }
    for &i in &sorted {
        if keep[i] && !reach[i] {
            let mut seen = HashSet::new();
            let mut at = i;
            while seen.insert(at) {
                let Some(j) = parent[at] else { break };
                at = j;
            }
            roots.push(at);
            mark(at, &mut reach);
        }
    }

    let mut rows = Vec::new();
    let mut done = vec![false; procs.len()];
    let mut stack: Vec<(usize, usize, u64, bool)> = roots.iter().rev().map(|&i| (i, 0, 0, true)).collect();
    while let Some((i, depth, guides, last)) = stack.pop() {
        if std::mem::replace(&mut done[i], true) {
            continue;
        }
        let children: Vec<usize> = kids[i].iter().copied().filter(|&k| !done[k]).collect();
        // While filtering, ignore collapsing, or matching rows would be hidden.
        let open = filtering || !collapsed.contains(&procs[i].key);
        rows.push(Row {
            p: procs[i].clone(),
            depth,
            guides,
            last,
            kids: !children.is_empty(),
            open,
            dim: !hit[i],
            dead: false,
        });
        if open {
            let below = if !last && depth < 64 { guides | 1 << depth } else { guides };
            let n = children.len();
            stack.extend(children.into_iter().enumerate().rev().map(|(k, c)| (c, depth + 1, below, k + 1 == n)));
        }
    }
    rows
}

struct Cache {
    procs: Arc<[Proc]>,
    cursor: Option<u64>,
    filter: String,
    sort: Sort<Col>,
    tree: bool,
    folds: u32,
    /// The `app:` filter matches the name on screen, so changing language means filtering again.
    lang: &'static str,
}

#[derive(Clone)]
enum Target {
    Proc {
        key: ProcKey,
        name: String,
        sig: Sig,
        session: bool,
    },
    /// `freeze`: freeze, otherwise end.
    App {
        key: Str,
        name: String,
        freeze: bool,
    },
}

struct Confirm {
    target: Target,
    fresh: bool,
}

/// Text of the confirm box.
struct Prompt {
    title: String,
    body: &'static str,
    /// Touches the desktop session: danger bar and a warning sentence.
    session: bool,
    yes: String,
}

/// Result of one action. The action thread translates nothing: language is the paint thread's business.
struct Outcome {
    /// The "doing what" phrase, to put into the error sentence.
    what: Msg,
    done: Msg,
    result: Result<(), String>,
    want: Option<(Str, apptab::Want)>,
}

struct Message {
    /// The message; when there is an `error` it is the "doing what" phrase.
    msg: Msg,
    error: Option<String>,
    since: f64,
}

pub struct Tables {
    pub filter: String,
    query: Query,
    sort: Sort<Col>,
    tree: bool,
    collapsed: HashSet<ProcKey>,
    folds: u32,
    rows: Vec<Row>,
    cache: Option<Cache>,
    stale: bool,
    pub selected: Option<ProcKey>,
    /// The latest record of the selected row, so it can still be named after it has died.
    last_seen: Proc,
    reveal: bool,
    offset: f32,
    confirm: Option<Confirm>,
    message: Option<Message>,
    tx: mpsc::Sender<Outcome>,
    rx: mpsc::Receiver<Outcome>,
    pub apps: apptab::State,
    /// Tests swap in a fake function so no real process is touched.
    pub act: fn(&Action) -> Result<(), String>,
}

impl Default for Tables {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            filter: String::new(),
            query: Query::default(),
            sort: Sort { key: Col::Cpu, desc: true },
            tree: false,
            collapsed: HashSet::new(),
            folds: 0,
            rows: Vec::new(),
            cache: None,
            stale: false,
            selected: None,
            last_seen: Proc::default(),
            reveal: false,
            offset: 0.0,
            confirm: None,
            message: None,
            tx,
            rx,
            apps: apptab::State::default(),
            act: act::run,
        }
    }
}

/// Rows to move for ↑ ↓ PgUp PgDn in this frame. Horizontal arrows are held too, so egui does not move focus away.
fn moves(ui: &Ui, table: Id, body: Rect) -> isize {
    let filter = egui::EventFilter { vertical_arrows: true, horizontal_arrows: true, ..Default::default() };
    ui.memory_mut(|m| m.set_focus_lock_filter(table, filter));
    let page = ((body.height() / ROW) as isize - 1).max(1);
    let keys = [(Key::ArrowDown, 1), (Key::ArrowUp, -1), (Key::PageDown, page), (Key::PageUp, -page)];
    ui.input_mut(|i| keys.map(|(key, n)| i.count_and_consume_key(Modifiers::NONE, key) as isize * n).iter().sum())
}

impl Tables {
    /// Pids in the order shown.
    #[cfg(test)]
    pub fn shown(&self) -> Vec<i32> {
        self.rows.iter().map(|r| r.p.key.pid).collect()
    }

    #[cfg(test)]
    pub fn cpu_of(&self, pid: i32) -> Option<f32> {
        self.rows.iter().find(|r| r.p.key.pid == pid).map(|r| r.p.cpu)
    }

    pub fn modal_open(&self) -> bool {
        self.confirm.is_some()
    }

    /// One of the two tables has the keyboard (as of the previous frame).
    pub fn has_focus(ctx: &egui::Context) -> bool {
        let focused = ctx.memory(|m| m.focused());
        ["mach-table", "mach-apps-table"].map(|id| Some(Id::unique(id))).contains(&focused)
    }

    /// Give the table the keyboard, so arrows work right away without clicking it first.
    pub fn focus(ctx: &egui::Context, apps: bool) {
        let id = Id::unique(if apps { "mach-apps-table" } else { "mach-table" });
        ctx.memory_mut(|m| {
            m.request_focus(id);
            // egui sees this arrow key too, and would push focus to the nearest button at the end of the frame.
            m.move_focus(egui::FocusDirection::None);
        });
    }

    /// The `/` key: enter the filter box without typing `/` into it.
    pub fn focus_filter(ctx: &egui::Context) {
        ctx.input_mut(|i| {
            i.events.retain(|e| !matches!(e, egui::Event::Text(t) if t == "/"));
        });
        ctx.memory_mut(|m| m.request_focus(filter_id()));
    }

    pub fn filter_box(&mut self, ui: &mut Ui, rect: Rect) {
        let id = filter_id();
        let mut layouter =
            |ui: &Ui, buf: &dyn egui::TextBuffer, _wrap: f32| ui.painter().layout_job(highlight(buf.as_str()));
        let hint = theme::rich(tr("Filter by name, or cpu>10, ram>500M, user:root"), Face::Text, 13.0, muted());
        // Background, magnifier and clear button belong to the whole frame; the input sits inside.
        // A click anywhere in the frame goes to the input.
        ui.painter().rect_filled(rect, theme::ROUND, panel());
        let frame = ui.interact(rect, Id::unique("mach-filter-frame"), Sense::click());
        let (c, line) = (pos2(rect.left() + 14.0, rect.center().y - 1.5), Stroke::new(1.5, muted()));
        ui.painter().circle_stroke(c, 4.5, line);
        ui.painter().line_segment([c + vec2(3.2, 3.2), c + vec2(7.0, 7.0)], line);
        let typed = !self.filter.is_empty();
        let inner = rect.with_min_x(rect.left() + 26.0).with_max_x(rect.right() - if typed { 28.0 } else { 4.0 });
        let edit = egui::TextEdit::singleline(&mut self.filter)
            .id(id)
            .hint_text(hint)
            .layouter(&mut layouter)
            .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(2, 4)))
            .align(Align2::LEFT_CENTER)
            .desired_width(inner.width() - 4.0);
        let mut res = ui.put(inner, edit);
        // Must come after `put`: for the input this was a click outside, and it just dropped its own focus.
        if frame.clicked() {
            res.request_focus();
        }
        res.widget_info(|| egui::WidgetInfo::labeled(egui::Role::TextInput, true, tr("Filter")));
        // egui drops focus on Esc by itself; all that is left is clearing the filter.
        // Swallow the key too, or the table below takes it as deselect.
        if res.lost_focus() && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.filter.clear();
            res.mark_changed();
        }
        if typed
            && cross(ui, pos2(rect.right() - 16.0, rect.center().y), "mach-filter-clear", tr("Clear filter")).clicked()
        {
            self.filter.clear();
            ui.memory_mut(|m| m.request_focus(id));
        }
        let ink = if res.has_focus() { accent() } else { rule() };
        ui.painter().rect_stroke(rect, theme::ROUND, Stroke::new(1.0, ink), egui::StrokeKind::Inside);
        self.query = query::parse(&self.filter);
        if !self.query.bad.is_empty() {
            let tip = trf("Not understood, so ignored: \"{words}\".", &[("words", &self.query.bad.join(" "))]);
            res.on_hover_text(tip);
        } else {
            res.on_hover_text(trf("Key {key}. Press ? to see all shortcuts.", &[("key", &"/")]));
        }
    }

    /// The Processes tab inside the area of `ui`. `live` is the live snapshot, the target of every action.
    pub fn procs(
        &mut self,
        ui: &mut Ui,
        snap: &Snapshot,
        live: &Snapshot,
        detail: Option<&Detail>,
        cursor: Option<u64>,
    ) {
        self.query = query::parse(&self.filter);
        self.receive(ui);
        let area = if self.selected.is_some() { ui.max_rect() } else { self.notice(ui) };
        let (list, pane) = split(area, self.selected.is_some());
        self.table(ui, list, snap, live, cursor);
        if let Some((pane, side)) = pane {
            self.detail_pane(ui, pane, side, snap, live, detail);
        }
        self.dialog(ui, live);
    }

    fn refresh(&mut self, ui: &Ui, body: Rect, snap: &Snapshot, cursor: Option<u64>) {
        let same_view = self.cache.as_ref().is_some_and(|c| {
            c.cursor == cursor
                && c.filter == self.filter
                && c.sort == self.sort
                && c.tree == self.tree
                && c.folds == self.folds
                && c.lang == lang().code
        });
        let new_data = self.cache.as_ref().is_none_or(|c| !Arc::ptr_eq(&c.procs, &snap.procs));
        let busy = mouse_busy(ui, body);
        if same_view && !new_data && !(self.stale && !busy) {
            return;
        }
        let built = build(
            &snap.procs,
            &snap.apps,
            &self.query,
            self.sort,
            self.tree,
            &self.collapsed,
            !self.filter.trim().is_empty(),
        );
        if same_view && busy {
            let built = built.into_iter().map(|r| Row { depth: 0, last: true, ..r }).collect();
            merge_held(
                &mut self.rows,
                built,
                |r| r.p.key,
                |r| match find(&snap.procs, r.p.key) {
                    Some(p) => (r.p, r.dead) = (p.clone(), false),
                    None => r.dead = true,
                },
            );
            self.stale = true;
        } else {
            self.rows = built;
            self.stale = false;
        }
        self.cache = Some(Cache {
            procs: snap.procs.clone(),
            cursor,
            filter: self.filter.clone(),
            sort: self.sort,
            tree: self.tree,
            folds: self.folds,
            lang: lang().code,
        });
    }

    fn table(&mut self, ui: &mut Ui, list: Rect, snap: &Snapshot, live: &Snapshot, cursor: Option<u64>) {
        let note = (cursor.is_some() && snap.rest.procs > 0).then(|| {
            trf(
                "Only the heaviest processes were kept for that moment ({kept}). Others: {n}, {cpu} CPU and {mem} in total.",
                &[
                    ("kept", &theme::count(snap.procs.len() as u64)),
                    ("n", &theme::count(snap.rest.procs.into())),
                    ("cpu", &theme::pct(snap.rest.cpu)),
                    ("mem", &theme::bytes(snap.rest.mem)),
                ],
            )
        });
        let x = Rangef::new(list.left() + 4.0, list.right() - 8.0);
        let note_h = footnote(ui, list, x, note);
        let cols = layout(&COLS, x, FLEX_MIN, Some(self.sort.key));
        let head = Rangef::new(list.top(), list.top() + HEAD);
        header(ui, &cols, head, &mut self.sort);
        self.tree_button(ui, &cols, head);
        if let Some((_, x)) = cols.iter().find(|c| c.0.key == Col::Net) {
            let rect = Rect::from_x_y_ranges(*x, head);
            ui.interact(rect, Id::unique("mach-net-tip"), Sense::hover()).on_hover_text(tr(TCP_NOTE));
        }
        if let Some((_, x)) = cols.iter().find(|c| c.0.key == Col::Cpu) {
            let rect = Rect::from_x_y_ranges(*x, head);
            ui.interact(rect, Id::unique("mach-cpu-tip"), Sense::hover()).on_hover_text(tr(CPU_NOTE));
        }

        let body = Rect::from_min_max(pos2(list.left(), head.max), pos2(list.right(), list.bottom() - note_h));
        self.refresh(ui, body, snap, cursor);

        let table_id = Id::unique("mach-table");
        // Registered before the rows: this area is only there to hold keyboard focus.
        let focus = ui.interact(body, table_id, Sense::click());
        focus.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Table, true, tr("Process table")));
        if focus.has_focus() && !self.modal_open() {
            self.arrows(ui, moves(ui, table_id, body));
        }

        if self.rows.is_empty() {
            let why = if self.filter.trim().is_empty() {
                tr("No processes were kept for this moment.")
            } else {
                tr("No process matches.")
            };
            let g = galley(ui, why, Face::Text, 13.0, muted(), body.width());
            put(ui, pos2(body.center().x, body.top() + 32.0), Align2::CENTER_CENTER, g);
            return;
        }

        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(body));
        child.set_clip_rect(body.intersect(ui.clip_rect()));
        child.spacing_mut().item_spacing = vec2(0.0, 0.0);
        let mut scroll = egui::ScrollArea::vertical().id_salt("mach-procs").auto_shrink(false);
        if std::mem::take(&mut self.reveal)
            && let Some(i) = self.rows.iter().position(|r| Some(r.p.key) == self.selected)
        {
            let top = i as f32 * ROW;
            let offset = self.offset.min(top).max(top + ROW - body.height());
            scroll = scroll.vertical_scroll_offset(offset.max(0.0));
        }
        let (mut clicked, mut folded, mut asked) = (None, None, None);
        let name_x = cols.iter().find(|c| c.0.key == Col::Name).map_or(Rangef::NOTHING, |c| c.1);
        let out = scroll.show_rows(&mut child, ROW, self.rows.len(), |ui, range| {
            for row in self.rows.get(range).unwrap_or_default() {
                let (_, rect) = ui.allocate_space(vec2(ui.available_width(), ROW));
                let res = ui.interact(rect, Id::unique(("mach-row", row.p.key)), Sense::click());
                let selected = self.selected == Some(row.p.key);
                res.widget_info(|| {
                    let label = format!("{} ({})", row.p.name, row.p.key.pid);
                    egui::WidgetInfo::selected(egui::Role::Button, true, selected, label)
                });
                if res.clicked() {
                    clicked = Some(row.p.key);
                }
                let lit = res.contains_pointer() || res.context_menu_opened();
                let paper = row_background(ui, rect, selected, lit);
                let (dash, cut) = paint_row(ui, rect, &cols, row, snap.sys.mem.total, paper);
                if self.tree && row.kids && fold_toggle(ui, &cols, rect, row) {
                    folded = Some(row.p.key);
                }
                res.context_menu(|ui| {
                    menu_title(ui, &format!("{} ({})", row.p.name, row.p.key.pid));
                    let now = find(&live.procs, row.p.key);
                    for (label, ink, sig) in signals(now) {
                        let text = theme::rich(label, Face::Text, 13.0, if now.is_some() { ink } else { muted() });
                        let item = ui.add_enabled(now.is_some(), egui::Button::new(text));
                        if item.on_disabled_hover_text(tr("No longer running.")).clicked() {
                            asked = Some((row.p.key, sig));
                        }
                    }
                });
                if res.hover_pos().is_some_and(|p| dash.iter().any(|d| d.contains(p.x))) {
                    res.on_hover_text_at_pointer(tr("No permission to read"));
                } else if cut && res.hover_pos().is_some_and(|p| name_x.contains(p.x)) {
                    let cmd: String = row.p.cmd.chars().take(300).collect();
                    let more = if cmd.len() < row.p.cmd.len() { "…" } else { "" };
                    res.on_hover_text_at_pointer(format!("{}\n{cmd}{more}", row.p.name).trim_end());
                }
            }
        });
        self.offset = out.state.clamped_offset().y;

        if let Some((key, sig)) = asked {
            self.ask_signal(ui.ctx(), live, key, sig, false);
        }
        if let Some(key) = folded {
            if !self.collapsed.remove(&key) {
                self.collapsed.insert(key);
            }
            self.folds = self.folds.wrapping_add(1);
            ui.ctx().request_repaint();
        } else if let Some(key) = clicked {
            // Clicking the selected row again closes the details pane.
            self.selected = (self.selected != Some(key)).then_some(key);
            ui.memory_mut(|m| m.request_focus(table_id));
            ui.ctx().request_repaint();
        }
    }

    fn tree_button(&mut self, ui: &mut Ui, cols: &[(&Column<Col>, Rangef)], y: Rangef) {
        let Some((_, x)) = cols.iter().find(|c| c.0.key == Col::Name) else { return };
        let rect = Rect::from_min_max(pos2(x.max - 44.0, y.min + 3.0), pos2(x.max - 4.0, y.max - 5.0));
        let res = ui.interact(rect, Id::unique("mach-tree"), Sense::click());
        res.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, self.tree, tr("Tree")));
        if res.clicked() {
            self.tree = !self.tree;
            ui.ctx().request_repaint();
        }
        let (fill, ink) = if self.tree { (accent(), canvas()) } else { (panel(), primary()) };
        ui.painter().rect_filled(rect, 0.0, fill);
        let edge = if res.hovered() { accent() } else { rule() };
        ui.painter().rect_stroke(rect, 0.0, Stroke::new(1.0, edge), egui::StrokeKind::Inside);
        let text = galley(ui, tr("Tree"), Face::Text, 12.0, ink, 40.0);
        ui.painter().galley(Align2::CENTER_CENTER.anchor_size(rect.center(), text.size()).min, text, ink);
        res.on_hover_text(tr("Arrange by parent and child (T key)"));
    }

    /// The `T` key, called when no text box is being typed in.
    pub fn toggle_tree(&mut self) {
        self.tree = !self.tree;
    }

    fn arrows(&mut self, ui: &Ui, step: isize) {
        if step == 0 {
            return;
        }
        let at = self.rows.iter().position(|r| Some(r.p.key) == self.selected);
        let next = match at {
            Some(i) => i.saturating_add_signed(step).min(self.rows.len().saturating_sub(1)),
            None => 0,
        };
        if let Some(r) = self.rows.get(next) {
            self.selected = Some(r.p.key);
            self.reveal = true;
            ui.ctx().request_repaint();
        }
    }

    fn detail_pane(
        &mut self,
        ui: &mut Ui,
        pane: Rect,
        side: bool,
        snap: &Snapshot,
        live: &Snapshot,
        detail: Option<&Detail>,
    ) {
        let Some(id) = self.selected else { return };
        let (mut ui, closed) = pane_frame(ui, pane, side);
        if closed {
            self.selected = None;
            ui.ctx().request_repaint();
        }
        let ui = &mut ui;
        let (left, width, top) = (pane.left() + 12.0, pane.width() - 24.0, pane.top());

        let now = find(&live.procs, id);
        let shown = find(&snap.procs, id).or(now);
        if let Some(p) = shown {
            self.last_seen = p.clone();
        }
        let Some(p) = shown else {
            if self.last_seen.key == id {
                let who = format!("{} ({})", self.last_seen.name, id.pid);
                let g = galley(ui, &who, Face::Strong, 15.0, primary(), width);
                put(ui, pos2(left, top + 16.0), Align2::LEFT_CENTER, g);
            }
            let g = galley(ui, tr("The process has already ended."), Face::Text, 13.0, muted(), width);
            put(ui, pos2(left, top + 42.0), Align2::LEFT_CENTER, g);
            self.message_line(ui, left, top + 68.0, width);
            return;
        };
        let p = p.clone();

        let title = if side { width - 28.0 } else { width * 0.5 };
        let name = galley(ui, &p.name, Face::Strong, 15.0, primary(), title);
        let name = put(ui, pos2(left, top + 17.0), Align2::LEFT_CENTER, name);
        let app = app_name(&live.apps, &p.app);
        let state = tr(state_name(p.state));
        let args: [(&str, &dyn std::fmt::Display); 4] =
            [("pid", &p.key.pid), ("user", &p.user), ("state", &state), ("app", &app)];
        let about = if app.is_empty() {
            trf("PID {pid}, {user}, {state}", &args)
        } else {
            trf("PID {pid}, {user}, {state}, part of {app}", &args)
        };
        let (at, room) = if side { (pos2(left, top + 38.0), width) } else { beside(name, pane) };
        let about = galley(ui, &about, Face::Text, 13.0, muted(), room);
        put(ui, at, Align2::LEFT_CENTER, about);

        let cmd: &str = if p.cmd.is_empty() { tr("Kernel thread, no command line.") } else { &p.cmd };
        let mut job = theme::job(cmd, Face::Text, 13.0, primary());
        job.wrap.max_width = width;
        job.wrap.max_rows = if side { 3 } else { 2 };
        job.wrap.break_anywhere = true;
        let cmd = ui.painter().layout_job(job);
        // The buttons are always near the top of the pane: in a short window the numbers get cut, not the buttons.
        let slot = if side {
            put(ui, pos2(left, top + 52.0), Align2::LEFT_TOP, cmd.clone()).bottom() + 16.0
        } else {
            top + 38.0
        };
        self.message_line(ui, left, slot, width);
        let mut y = self.buttons(ui, pos2(left, slot + 11.0), width, now, live);
        y = if side { y + 14.0 } else { put(ui, pos2(left, y + 8.0), Align2::LEFT_TOP, cmd).bottom() + 6.0 };

        let d = detail.filter(|d| d.key == id);
        let waiting = if now.is_some() { tr("reading") } else { "-" };
        let text = |f: &dyn Fn(&Detail) -> String| {
            d.map_or_else(|| waiting.to_owned(), |d| Some(f(d)).filter(|s| !s.is_empty()).unwrap_or("-".into()))
        };
        let size = |b: u64| if b == 0 { "0".into() } else { theme::bytes(b) };
        let paths = known([
            (key("Program"), text(&|d| d.exe.clone())),
            (key("Folder"), text(&|d| d.cwd.clone())),
            (key("Cgroup"), text(&|d| d.cgroup.clone())),
            (key("Parents"), ancestors(&live.procs, &p)),
            (key("Started"), text(&|d| theme::clock(d.started_wall))),
        ]);
        let numbers = known([
            (if cfg!(windows) { key("Handles") } else { key("Open files") }, text(&|d| theme::count(d.fds.into()))),
            (key("PSS"), text(&|d| size(d.pss))),
            (key("Swap"), text(&|d| size(d.vm_swap))),
            (key("Bytes read"), text(&|d| size(d.read_total))),
            (key("Bytes written"), text(&|d| size(d.write_total))),
        ]);
        let (at, numbers_at, value_w) = if side {
            (pos2(left, y), pos2(left, y + 100.0), width - 68.0)
        } else {
            let split = left + width - 220.0;
            (pos2(left, y), pos2(split, y), split - left - 80.0)
        };
        for (i, (k, v)) in paths.iter().enumerate() {
            let y = at.y + 9.0 + i as f32 * 18.0;
            let g = galley(ui, k, Face::Text, 13.0, muted(), 64.0);
            put(ui, pos2(left, y), Align2::LEFT_CENTER, g);
            let g = galley(ui, v, Face::Text, 13.0, primary(), value_w);
            let r = put(ui, pos2(left + 68.0, y), Align2::LEFT_CENTER, g);
            ui.interact(r, Id::unique(("mach-path", i)), Sense::hover()).on_hover_text(v);
        }
        pairs(ui, numbers_at, if side { width } else { 220.0 }, &numbers);
    }

    /// Returns the bottom of the button row.
    fn buttons(&mut self, ui: &mut Ui, at: egui::Pos2, width: f32, now: Option<&Proc>, live: &Snapshot) -> f32 {
        let mut row = button_row(ui, at, width);
        let nice = now.map_or(0, |p| p.nice);
        let button = |row: &mut Ui, label: &str, ink: Color32, enabled: bool| {
            let ink = if enabled { ink } else { muted() };
            row.add_enabled(enabled, egui::Button::new(theme::rich(label, Face::Text, 13.0, ink))).clicked()
        };
        let on = now.is_some();
        let mut signal = None;
        for (label, ink, sig) in signals(now) {
            if button(&mut row, label, ink, on) {
                signal = Some(sig);
            }
        }
        let lower = button(&mut row, tr("Nice −"), primary(), on && nice > -20);
        let raise = button(&mut row, tr("Nice +"), primary(), on && nice < 19);
        if !on {
            let g = galley(&row, tr("No longer running."), Face::Text, 13.0, muted(), row.available_width());
            row.add(egui::Label::new(g).selectable(false));
        }
        let bottom = row.min_rect().bottom();
        let Some(p) = now else { return bottom };
        if lower || raise {
            let to = if lower { p.nice.saturating_sub(1) } else { p.nice.saturating_add(1) };
            let name = Arg::Text(format!("{} ({})", p.name, p.key.pid).into());
            let msg = |k| Msg::new(k).with("name", name.clone()).with("to", Arg::Text(to.to_string().into()));
            let (what, done) = (msg(key("change nice of {name} to {to}")), msg(key("Changed nice of {name} to {to}.")));
            self.run(row.ctx(), what, done, Action::Renice(p.key, to), None);
        }
        if let Some(sig) = signal {
            self.ask_signal(ui.ctx(), live, p.key, sig, false);
        }
        bottom
    }

    /// Send a signal, asking first if needed or when `always`. Does nothing if the process has exited.
    fn ask_signal(&mut self, ctx: &egui::Context, live: &Snapshot, target: ProcKey, sig: Sig, always: bool) {
        let Some(p) = find(&live.procs, target) else { return };
        let app = live.apps.iter().find(|a| a.key == p.app);
        // A login scope (`session-N.scope`) is beyond the right to limit and freeze, so its guard is NoPerm or Own,
        // but processes inside still take signals, and they hold the whole session: startplasma, a compositor started
        // from a tty.
        let session = app.is_some_and(|a| a.guard == Guard::Session || a.kind == AppKind::Session);
        // KILL always asks. Touching the desktop session, TERM and STOP ask too: stopping the compositor freezes the
        // screen. If the app cannot be looked up we do not know whether it is in the session, so ask as well.
        if always || sig == Sig::Kill || (sig != Sig::Cont && (session || app.is_none())) {
            let name = format!("{} ({})", p.name, p.key.pid);
            self.confirm = Some(Confirm { target: Target::Proc { key: p.key, name, sig, session }, fresh: true });
            ctx.request_repaint();
        } else {
            self.signal(ctx, p.key, &format!("{} ({})", p.name, p.key.pid), sig);
        }
    }

    fn signal(&mut self, ctx: &egui::Context, target: ProcKey, name: &str, sig: Sig) {
        let (what, done) = match sig {
            Sig::Term if !LINUX => (key("terminate {name}"), key("Asked {name} to quit.")),
            Sig::Term => (key("terminate {name}"), key("Terminated {name}.")),
            Sig::Kill => (key("kill {name}"), key("Killed {name}.")),
            Sig::Stop => (key("pause {name}"), key("Paused {name}.")),
            Sig::Cont => (key("resume {name}"), key("Resumed {name}.")),
        };
        let msg = |k| Msg::new(k).with("name", Arg::Text(name.into()));
        self.run(ctx, msg(what), msg(done), Action::Signal(target, sig), None);
    }

    /// Runs on its own thread, the result comes back through `rx`.
    fn run(&mut self, ctx: &egui::Context, what: Msg, done: Msg, action: Action, want: Option<(Str, apptab::Want)>) {
        let (tx, ctx, act) = (self.tx.clone(), ctx.clone(), self.act);
        std::thread::spawn(move || {
            let result = act(&action);
            // The window has closed, so nobody is left to receive.
            let _ = tx.send(Outcome { what, done, result, want });
            ctx.request_repaint_after(Duration::from_millis(1));
        });
    }

    fn receive(&mut self, ui: &Ui) {
        let now = ui.input(|i| i.time);
        while let Ok(Outcome { what, done, result, want }) = self.rx.try_recv() {
            let (msg, error) = match result {
                Ok(()) => (done, None),
                Err(e) => (what, Some(e)),
            };
            if let (None, Some((app, want))) = (&error, want) {
                self.apps.expect(app, want, now);
            }
            self.message = Some(Message { msg, error, since: now });
        }
        if let Some(m) = &self.message {
            let left = MSG_SECS - (now - m.since);
            if left <= 0.0 {
                self.message = None;
            } else {
                ui.ctx().request_repaint_after(Duration::from_secs_f64(left));
            }
        }
    }

    fn message_line(&self, ui: &mut Ui, x: f32, y: f32, width: f32) {
        let Some(m) = &self.message else { return };
        let text = match &m.error {
            Some(e) => trf("Could not {what}: {e}", &[("what", &m.msg), ("e", e)]),
            None => m.msg.to_string(),
        };
        line(ui, pos2(x, y), &text, if m.error.is_some() { danger() } else { primary() }, width);
    }

    /// Result of a menu action while the details pane is closed:
    /// one line under the table. Returns the rest for the table.
    fn notice(&self, ui: &mut Ui) -> Rect {
        let area = ui.max_rect();
        if self.message.is_none() {
            return area;
        }
        let y = area.bottom() - 28.0;
        hline(ui, area.x_range(), y);
        self.message_line(ui, area.left() + 12.0, y + 14.0, area.width() - 24.0);
        area.with_max_y(y)
    }

    /// Text for the open box. `Err` when the target has changed so much that there is nothing left to ask.
    fn prompt(target: &Target, live: &Snapshot) -> Result<Prompt, Msg> {
        match target {
            Target::Proc { key: id, name, sig, session } => {
                if find(&live.procs, *id).is_none() {
                    return Err(Msg::new("{name} has ended.").with("name", Arg::Text(name.as_str().into())));
                }
                let body = match sig {
                    Sig::Kill => tr("The process is shut down at once, unsaved data is lost."),
                    Sig::Stop => tr("The process stays still until it is resumed."),
                    _ => tr("The process is asked to exit."),
                };
                let yes = match sig {
                    Sig::Term => key("Terminate {name}"),
                    Sig::Kill => key("Kill {name}"),
                    Sig::Stop => key("Pause {name}"),
                    Sig::Cont => key("Resume {name}"),
                };
                let yes = trf(yes, &[("name", name)]);
                Ok(Prompt { title: question(&yes), body, session: *session, yes })
            }
            Target::App { key, name, freeze } => apptab::prompt(live, key, name, *freeze),
        }
    }

    fn dialog(&mut self, ui: &mut Ui, live: &Snapshot) {
        let Some(c) = &mut self.confirm else { return };
        // The target died or changed while asking, so there is nothing left to ask.
        let p = match Self::prompt(&c.target, live) {
            Ok(p) => p,
            Err(msg) => {
                self.message = Some(Message { msg, error: None, since: ui.input(|i| i.time) });
                self.confirm = None;
                ui.ctx().request_repaint();
                return;
            }
        };
        let fresh = std::mem::take(&mut c.fresh);
        let target = c.target.clone();
        let mut choice = None;
        let frame = egui::Frame::new().fill(canvas()).stroke(Stroke::new(1.0, primary()));
        let modal = egui::Modal::new(Id::unique("mach-confirm"))
            .frame(frame)
            .backdrop_color(theme::veil())
            .show(ui.ctx(), |ui| {
                ui.set_width(420.0);
                ui.spacing_mut().item_spacing.y = 0.0;
                if p.session {
                    let (_, bar) = ui.allocate_space(vec2(420.0, 8.0));
                    ui.painter().rect_filled(bar, 0.0, danger());
                }
                egui::Frame::new().inner_margin(16).show(ui, |ui| {
                    ui.label(theme::rich(&p.title, Face::Strong, 15.0, primary()));
                    ui.add_space(8.0);
                    ui.label(theme::rich(p.body, Face::Text, 13.0, primary()));
                    if p.session {
                        let warn = tr(
                            "It is part of your desktop session. This may kill your screen and everything open in the session.",
                        );
                        ui.add_space(8.0);
                        ui.label(theme::rich(warn, Face::Strong, 13.0, danger()));
                    }
                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().button_padding = vec2(12.0, 5.0);
                        let no = ui.button(theme::rich(tr("Cancel"), Face::Text, 13.0, primary()));
                        // Enter lands on "Cancel", never on the destructive button.
                        if fresh {
                            no.request_focus();
                        }
                        if no.has_focus() {
                            let ring = no.rect.expand(2.0);
                            ui.painter().rect_stroke(ring, 0.0, Stroke::new(1.5, accent()), egui::StrokeKind::Outside);
                        }
                        if no.clicked() {
                            choice = Some(false);
                        }
                        ui.add_space(8.0);
                        if ui.button(theme::rich(&p.yes, Face::Strong, 13.0, danger())).clicked() {
                            choice = Some(true);
                        }
                    });
                });
            });
        if modal.should_close() {
            choice = choice.or(Some(false));
        }
        if let Some(yes) = choice {
            self.confirm = None;
            if yes {
                match target {
                    Target::Proc { key, name, sig, .. } => self.signal(ui.ctx(), key, &name, sig),
                    Target::App { key, name, freeze } => self.confirmed_app(ui.ctx(), live, &key, &name, freeze),
                }
            }
            ui.ctx().request_repaint();
        }
    }
}

/// One line of text centered vertically; cut if too long, hover shows it all.
fn line(ui: &mut Ui, at: egui::Pos2, text: &str, ink: Color32, width: f32) {
    let g = galley(ui, text, Face::Text, 13.0, ink, width);
    let cut = g.elided;
    let rect = put(ui, at, Align2::LEFT_CENTER, g);
    if cut {
        ui.interact(rect, Id::unique(("mach-line", text)), Sense::hover()).on_hover_text(text);
    }
}

/// The target's name at the top of the right-click menu.
fn menu_title(ui: &mut Ui, name: &str) {
    let g = galley(ui, name, Face::Strong, 13.0, muted(), 240.0);
    ui.add(egui::Label::new(g).selectable(false));
    ui.separator();
}

const CPU_NOTE: &str = key("100% is one full core. Blank means less than 0.05%.");
const TCP_NOTE: &str = key("TCP only. UDP, QUIC and containers are not seen.");

/// The three signals for a process: (label, color, signal). When stopped, the third button resumes.
fn signals(now: Option<&Proc>) -> [(&'static str, Color32, Sig); 3] {
    let stopped = now.is_some_and(|p| p.state == b'T');
    [
        (tr("Terminate"), primary(), Sig::Term),
        (tr("Kill"), danger(), Sig::Kill),
        if stopped { (tr("Resume"), primary(), Sig::Cont) } else { (tr("Pause"), primary(), Sig::Stop) },
    ]
}

/// Room for the secondary line on the same row as the name: start point and width, leaving room for the close button.
fn beside(name: Rect, pane: Rect) -> (egui::Pos2, f32) {
    let x = name.right() + 12.0;
    (pos2(x, name.center().y + 1.0), pane.right() - 40.0 - x)
}

/// Button row of the details pane, wraps by itself when out of room.
fn button_row(ui: &mut Ui, at: egui::Pos2, width: f32) -> Ui {
    let layout = egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(true);
    let rect = Rect::from_min_size(at, vec2(width, 26.0));
    let mut row = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(layout));
    row.spacing_mut().item_spacing = vec2(8.0, 6.0);
    row.spacing_mut().button_padding = vec2(10.0, 4.0);
    row
}

fn question(action: &str) -> String {
    trf("{action}?", &[("action", &action)])
}

/// Ancestor chain from the root down to the parent, at most 6 generations; stops when ppids loop.
fn ancestors(procs: &[Proc], p: &Proc) -> String {
    let mut chain: Vec<String> = Vec::new();
    let mut seen = vec![p.key.pid];
    let mut at = p.ppid;
    while chain.len() < 6 && !seen.contains(&at) {
        let Some(up) = procs.binary_search_by_key(&at, |p| p.key.pid).ok().and_then(|i| procs.get(i)) else { break };
        chain.push(format!("{} ({})", up.name, at));
        seen.push(at);
        at = up.ppid;
    }
    if chain.is_empty() {
        return "-".into();
    }
    chain.reverse();
    chain.join(" → ")
}

/// One segment per token; a token with bad syntax is in the danger color and underlined.
fn highlight(text: &str) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let mut at = 0;
    let space = |job: &mut egui::text::LayoutJob, s: &str| {
        if let Some(f) = theme::job(s, Face::Text, 13.0, primary()).sections.first().filter(|_| !s.is_empty()) {
            job.append(s, 0.0, f.format.clone());
        }
    };
    // Same splitting as `query::parse`, so `app="a b"` is highlighted as one token.
    for token in query::tokens(text) {
        let start = token.as_ptr() as usize - text.as_ptr() as usize;
        space(&mut job, &text[at..start]);
        at = start + token.len();
        let bad = !query::parse(token).bad.is_empty();
        let mut one = theme::job(token, Face::Text, 13.0, if bad { danger() } else { primary() });
        if let Some(s) = one.sections.first_mut() {
            if bad {
                s.format.underline = Stroke::new(1.0, danger());
            }
            job.append(token, 0.0, s.format.clone());
        }
    }
    space(&mut job, &text[at..]);
    job
}

fn name_left(x: Rangef, row: &Row) -> f32 {
    x.min + PAD + row.depth.min(DEPTH_MAX) as f32 * INDENT
}

/// Paint the cells of one row; returns the x ranges of the dash cells for showing tooltips.
fn paint_row(
    ui: &Ui,
    rect: Rect,
    cols: &[(&Column<Col>, Rangef)],
    row: &Row,
    ram: u64,
    paper: Color32,
) -> (Vec<Rangef>, bool) {
    let p = &row.p;
    let faint = row.dim || row.dead;
    let ink = if faint { muted() } else { primary() };
    let mid = rect.center().y;
    let (mut dashes, mut cut) = (Vec::new(), false);
    for &(c, x) in cols {
        let room = x.span() - 2.0 * PAD;
        let number = |s: String| cell(ui, x, mid, true, galley(ui, &s, Face::Num, 13.0, ink, room));
        let text = |s: &str| cell(ui, x, mid, c.right, galley(ui, s, Face::Text, 13.0, ink, room));
        // Faint text on a filled cell is hard to read, so a faint row has no cell fill.
        let hot = |s: String, level| heat(ui, rect, x, &s, paper, if faint { None } else { level }, ink);
        let mut dash = || {
            dash_mark(ui, x, mid, muted());
            dashes.push(x);
        };
        match c.key {
            Col::Pid => number(p.key.pid.to_string()),
            Col::Name => cut = paint_name(ui, rect, x, row, ink),
            Col::User => text(&p.user),
            Col::Cpu => hot(cpu_text(p.cpu), cpu_level(p.cpu)),
            Col::Ram => hot(theme::bytes(p.mem), mem_level(p.mem, ram)),
            Col::Disk if p.io_ok => hot(theme::bytes(whole(p.io_r + p.io_w)), disk_level(p.io_r + p.io_w)),
            Col::Net if p.net_ok => hot(theme::bytes(whole(p.net_rx + p.net_tx)), net_level(p.net_rx + p.net_tx)),
            Col::Disk | Col::Net => dash(),
            Col::Gpu => hot(theme::pct(p.gpu), gpu_level(p.gpu)),
            // Every process has a thread, so 0 means it could not be read.
            Col::Threads if p.threads == 0 => dash(),
            Col::Threads => number(theme::count(p.threads.into())),
            Col::Nice => heat(ui, rect, x, &p.nice.to_string().replace('-', "−"), paper, None, ink),
            Col::State => text(tr(if row.dead { key("exited") } else { state_name(p.state) })),
        }
    }
    (dashes, cut)
}

/// Tree lines, name, then the faint command line if there is room. Returns `true` when some text is not fully shown.
fn paint_name(ui: &Ui, rect: Rect, x: Rangef, row: &Row, ink: Color32) -> bool {
    let line = |a: egui::Pos2, b: egui::Pos2| {
        ui.painter().line_segment([a, b], Stroke::new(1.0, rule()));
    };
    let tree = row.depth > 0 || row.kids;
    let mut left = x.min + PAD;
    if tree {
        let depth = row.depth.min(DEPTH_MAX);
        let at = |l: usize| x.min + PAD + (l - 1) as f32 * INDENT + INDENT / 2.0;
        for l in 1..depth {
            if row.guides & 1 << l != 0 {
                line(pos2(at(l), rect.top()), pos2(at(l), rect.bottom()));
            }
        }
        if depth > 0 {
            let down = if row.last { rect.center().y } else { rect.bottom() };
            line(pos2(at(depth), rect.top()), pos2(at(depth), down));
            let end = name_left(x, row) + if row.kids { 1.0 } else { INDENT - 3.0 };
            line(pos2(at(depth), rect.center().y), pos2(end, rect.center().y));
        }
        left = name_left(x, row) + INDENT;
    }
    // Leave room so the ellipsis does not touch the next column.
    let room = (x.max - PAD - left).max(0.0);
    let name = galley(ui, &row.p.name, Face::Text, 14.0, ink, room);
    let used = name.size().x;
    let mut cut = name.elided;
    cell(ui, Rangef::new(left - PAD, x.max), rect.center().y, false, name);
    let rest = room - used - 8.0;
    if row.p.cmd.is_empty() {
        return cut;
    }
    if rest >= 48.0 {
        let cmd = galley(ui, &row.p.cmd, Face::Text, 12.0, muted(), rest);
        cut |= cmd.elided;
        cell(ui, Rangef::new(left + used + 8.0 - PAD, x.max), rect.center().y, false, cmd);
    } else {
        cut = true;
    }
    cut
}

/// Triangle to collapse or expand a branch. Returns `true` when clicked.
fn fold_toggle(ui: &mut Ui, cols: &[(&Column<Col>, Rangef)], row_rect: Rect, row: &Row) -> bool {
    let Some((_, x)) = cols.iter().find(|c| c.0.key == Col::Name) else { return false };
    let c = pos2(name_left(*x, row) + INDENT / 2.0, row_rect.center().y);
    let label = if row.open { key("Collapse branch {pid}") } else { key("Expand branch {pid}") };
    let label = trf(label, &[("pid", &row.p.key.pid)]);
    triangle(ui, c, Id::unique(("mach-fold", row.p.key)), row.open, &label)
}

/// Column names with the sort arrow must fit the column, in every language.
#[cfg(test)]
fn heads_fit<K>(cols: &[Column<K>]) {
    let h = theme::testkit::harness([100.0, 100.0], 1.0).build_ui(|_| {});
    for lang in crate::i18n::LANGS {
        assert!(crate::i18n::set(lang.code));
        for c in cols.iter().filter(|c| c.width > 0.0 && !c.plain) {
            for arrow in ["↓", "↑"] {
                let title = format!("{} {arrow}", tr(c.title));
                let g = h.ctx.fonts_mut(|f| f.layout_job(theme::job(&title, Face::Strong, 12.0, primary())));
                assert!(
                    g.size().x <= c.width,
                    "{}: {title} is {} wide in a column of {}",
                    lang.code,
                    g.size().x,
                    c.width
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_titles_fit_with_their_arrow() {
        heads_fit(&COLS);
    }

    fn proc(pid: i32, ppid: i32, name: &str, cpu: f32) -> Proc {
        Proc { key: ProcKey { pid, start: 1 }, ppid, name: name.into(), cpu, ..Proc::default() }
    }

    fn run(procs: &[Proc], filter: &str, sort: Sort<Col>, tree: bool, collapsed: &[i32]) -> Vec<(i32, usize, bool)> {
        let collapsed = collapsed.iter().map(|&pid| ProcKey { pid, start: 1 }).collect();
        build(procs, &[], &query::parse(filter), sort, tree, &collapsed, !filter.is_empty())
            .iter()
            .map(|r| (r.p.key.pid, r.depth, r.dim))
            .collect()
    }

    const CPU: Sort<Col> = Sort { key: Col::Cpu, desc: true };

    fn pids(rows: &[(i32, usize, bool)]) -> Vec<i32> {
        rows.iter().map(|r| r.0).collect()
    }

    #[test]
    fn sort_ties_put_the_smaller_pid_first() {
        let procs = [proc(1, 0, "b", 5.0), proc(2, 0, "A", 9.0), proc(3, 0, "c", 5.0), proc(4, 0, "a", f32::NAN)];
        assert_eq!(pids(&run(&procs, "", CPU, false, &[])), [2, 1, 3, 4]);
        assert_eq!(pids(&run(&procs, "", Sort { key: Col::Cpu, desc: false }, false, &[])), [4, 1, 3, 2]);
        assert_eq!(pids(&run(&procs, "", Sort { key: Col::Name, desc: false }, false, &[])), [2, 4, 1, 3]);
    }

    #[test]
    fn unreadable_sorts_after_zero() {
        let ok = Proc { io_ok: true, ..proc(2, 0, "a", 0.0) };
        let procs = [proc(1, 0, "b", 0.0), ok];
        assert_eq!(pids(&run(&procs, "", Sort { key: Col::Disk, desc: true }, false, &[])), [2, 1]);
    }

    #[test]
    fn tree_missing_parent_and_ppid_loop() {
        // 1 → 2 → 3; 7 has a parent that is not listed; 4 ↔ 5 is a loop, 6 hangs under 5; 8 is its own parent.
        let procs = [
            proc(1, 0, "a", 0.0),
            proc(2, 1, "b", 0.0),
            proc(3, 2, "c", 0.0),
            proc(4, 5, "d", 0.0),
            proc(5, 4, "e", 0.0),
            proc(6, 5, "f", 0.0),
            proc(7, 999, "g", 0.0),
            proc(8, 8, "h", 0.0),
        ];
        let rows = run(&procs, "", CPU, true, &[]);
        let shape: Vec<(i32, usize)> = rows.iter().map(|r| (r.0, r.1)).collect();
        assert_eq!(shape, [(1, 0), (2, 1), (3, 2), (7, 0), (8, 0), (4, 0), (5, 1), (6, 2)]);
        // Collapsing a branch hides its descendants, it does not push them out as roots.
        assert_eq!(pids(&run(&procs, "", CPU, true, &[1, 4])), [1, 7, 8, 4]);
    }

    #[test]
    fn filtered_tree_keeps_faded_ancestors() {
        let procs = [proc(1, 0, "init", 0.0), proc(2, 1, "shell", 0.0), proc(3, 2, "cargo", 0.0), proc(4, 1, "x", 0.0)];
        // While filtering, a collapsed branch still opens.
        assert_eq!(run(&procs, "cargo", CPU, true, &[1]), [(1, 0, true), (2, 1, true), (3, 2, false)]);
        assert_eq!(pids(&run(&procs, "cargo", CPU, false, &[])), [3]);
    }

    #[test]
    fn zero_cells_are_blank_and_units_line_up() {
        let ink = primary();
        let text = |s: &str| figure(s, ink).text;
        assert_eq!([text("6.6 GiB"), text("883 B"), text("64%")], ["6.6 GiB", "883 B  ", "64%"]);
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let drawn = |s: &str| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(200.0, 50.0))),
                ..Default::default()
            };
            let row = Rect::from_min_size(pos2(0.0, 0.0), vec2(200.0, ROW));
            let out = ctx.run_ui(input, |ui| heat(ui, row, Rangef::new(0.0, 80.0), s, canvas(), cpu_level(50.0), ink));
            let n = out.shapes.len();
            out.drop_without_applying_deltas();
            n
        };
        let nothing = drawn("0");
        assert_eq!(drawn("0.0%"), nothing);
        assert_eq!(drawn("0.1%"), nothing + 2, "cell fill and text");
    }

    #[test]
    fn narrow_drops_columns_but_keeps_cpu_and_ram() {
        let keys = |w: f32, by| -> Vec<Col> {
            layout(&COLS, Rangef::new(0.0, w), FLEX_MIN, Some(by)).iter().map(|c| c.0.key).collect()
        };
        assert_eq!(keys(1440.0 - SIDE_W - 12.0, Col::Cpu).len(), COLS.len());
        // Width of the table part in a 1440 window: only GPU is dropped.
        let mid = keys(808.0, Col::Cpu);
        assert!(!mid.contains(&Col::Gpu) && mid.len() == COLS.len() - 1, "{mid:?}");
        let mid = keys(738.0, Col::Cpu);
        assert!(!mid.contains(&Col::Gpu) && !mid.contains(&Col::Disk) && mid.contains(&Col::Nice), "{mid:?}");
        assert_eq!(keys(200.0, Col::Cpu), [Col::Name, Col::Cpu, Col::Ram]);
        // The column being sorted is kept, even though it is normally the first dropped.
        assert_eq!(keys(200.0, Col::Gpu), [Col::Name, Col::Cpu, Col::Ram, Col::Gpu]);
    }

    #[test]
    fn ancestors_stop_at_a_loop() {
        let procs = [proc(1, 2, "a", 0.0), proc(2, 1, "b", 0.0), proc(3, 2, "c", 0.0)];
        assert_eq!(ancestors(&procs, &procs[2]), "a (1) → b (2)");
        assert_eq!(ancestors(&procs, &proc(9, 0, "z", 0.0)), "-");
    }

    #[test]
    fn bad_tokens_are_drawn_red() {
        let job = highlight("cpu>5  ram>abc naïve");
        assert_eq!(job.text, "cpu>5  ram>abc naïve");
        let red: Vec<&str> = job
            .sections
            .iter()
            .filter(|s| s.format.color == danger())
            .map(|s| &job.text[s.byte_range.start.0..s.byte_range.end.0])
            .collect();
        assert_eq!(red, ["ram>abc"]);
    }

    /// A measurement, not a pass/fail check: `cargo test --release bench_draw_time -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_draw_time() {
        let base = crate::fake::fake(300);
        let live = base.live().unwrap();
        let procs: Vec<Proc> = (0..1300)
            .map(|i| {
                let mut p = live.procs[i % live.procs.len()].clone();
                p.key.pid = 1 + i as i32;
                p.ppid = i as i32 / 8;
                p.cpu = (i * 37 % 101) as f32;
                p
            })
            .collect();
        let snap = Snapshot { procs: procs.into(), ..live.clone() };
        for tree in [false, true] {
            let mut t = Tables { tree, ..Tables::default() };
            t.selected = Some(snap.procs[700].key);
            let times = std::rc::Rc::new(std::cell::RefCell::new(Vec::<Duration>::new()));
            let (inner, snap) = (times.clone(), snap.clone());
            let mut h = theme::testkit::harness([820.0, 784.0], 1.0).build_ui(move |ui| {
                let start = std::time::Instant::now();
                t.procs(ui, &snap, &snap, None, None);
                inner.borrow_mut().push(start.elapsed());
            });
            h.run_steps(200);
            let mut times = times.borrow_mut();
            let first = times[0];
            let half = times.len() / 2;
            let mut rest = times.split_off(half);
            rest.sort_unstable();
            println!(
                "tree={tree}: first frame (filter + sort) {first:?}, unchanged list: median {:?}, p95 {:?}",
                rest[rest.len() / 2],
                rest[rest.len() * 95 / 100]
            );
        }
    }
}
