//! Compare tab: marks A and B, and what changed from A to B. Contract: docs/PLAN.md section 7.4.

use crate::apps::display_name;
use crate::history::{self, DiffRow, History, Metric};
use crate::i18n::{key, tr, trf};
use crate::model::{Level, Snapshot, Str};
use crate::strata::Sel;
use crate::tables::{Column, cell, layout, row_background};
use crate::theme::{self, Face, accent, canvas, muted, primary, rule};
use crate::ui::{galley, hline, put, shape, vline};
use eframe::egui::{self, Align2, Color32, Id, Rangef, Rect, Sense, Ui, pos2, vec2};

const ROW: f32 = 24.0;
const HEAD: f32 = 28.0;
/// A tab lower than this shrinks the A and B boxes to `LOW_SIDES_H`.
const LOW: f32 = 420.0;
const LOW_SIDES_H: f32 = 40.0;
const SIDES_H: f32 = 104.0;
/// A half page narrower than this needs three lines for the verdict.
const TIGHT: f32 = 300.0;
const LINE_H: f32 = 16.0;
const BETWEEN_H: f32 = 36.0;
/// Minimum room for the name column before the bar column has to be dropped.
const NAME_MIN: f32 = 128.0;

#[derive(Clone, Copy, PartialEq)]
enum Col {
    Name,
    Measure,
    A,
    Bar,
    B,
    Change,
}

const fn col(key: Col, title: &'static str, width: f32, drop: u8, right: bool) -> Column<Col> {
    Column { key, title, width, drop, right, desc_first: false, plain: matches!(key, Col::Bar) }
}

const COLS: [Column<Col>; 6] = [
    col(Col::Name, key("Name"), 0.0, 0, false),
    col(Col::Measure, key("Measure"), 68.0, 0, false),
    col(Col::A, "A", 112.0, 0, true),
    col(Col::Bar, "", 140.0, 1, false),
    col(Col::B, "B", 112.0, 0, true),
    col(Col::Change, key("Change"), 100.0, 0, true),
];

/// One side of one row.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Val {
    Is(f32),
    /// Missing from a snapshot that has every app: the app is not running, so it is 0.
    Stopped,
    /// The history snapshot only keeps the top-K: the amount is unknown.
    Outside,
    /// It is there but its number cannot be read.
    Unknown,
}

impl Val {
    fn of(v: Option<f32>, key: Option<&Str>, s: &Snapshot) -> Self {
        match (v, key) {
            (Some(v), _) => Val::Is(v),
            (None, Some(key)) if !s.apps.iter().any(|a| a.key == *key) => {
                if s.rest.apps == 0 {
                    Val::Stopped
                } else {
                    Val::Outside
                }
            }
            _ => Val::Unknown,
        }
    }

    fn number(self) -> Option<f32> {
        match self {
            Val::Is(v) => Some(v),
            Val::Stopped => Some(0.0),
            Val::Outside | Val::Unknown => None,
        }
    }
}

struct Line {
    row: DiffRow,
    a: Val,
    b: Val,
    /// The bar is full when the change equals this: for an app, the largest change of the same measure; for the whole
    /// machine, the capacity.
    max: f32,
}

impl Line {
    fn change(&self) -> Option<f32> {
        Some(self.b.number()? - self.a.number()?)
    }
}

enum Item {
    Heading(&'static str),
    Row(usize),
    NoApps,
}

struct Cache {
    /// (seq of A, seq of B, whether side B is the live snapshot).
    key: (u64, u64, bool),
    lines: Vec<Line>,
    items: Vec<Item>,
}

#[derive(Default)]
pub struct Compare {
    cache: Option<Cache>,
    #[cfg(test)]
    pub builds: u32,
}

fn build(a: &Snapshot, b: &Snapshot, id: (u64, u64, bool)) -> Cache {
    let mut lines: Vec<Line> = history::diff(a, b)
        .into_iter()
        .map(|row| {
            let (va, vb) = (Val::of(row.a, row.key.as_ref(), a), Val::of(row.b, row.key.as_ref(), b));
            Line { row, a: va, b: vb, max: 0.0 }
        })
        .collect();
    for i in 0..lines.len() {
        let Some(l) = lines.get(i) else { break };
        let max = if l.row.key.is_none() {
            // The whole machine has one row per measure: dividing by the largest row would fill every bar, so divide by
            // capacity.
            let both = |f: fn(&Snapshot) -> u64| f(a).max(f(b)) as f32;
            match l.row.metric {
                Metric::Cpu | Metric::Gpu => 100.0,
                Metric::Mem => both(|s| s.sys.mem.total),
                Metric::Swap => both(|s| s.sys.mem.swap_total),
                // Disk and network have no ceiling: compare with the larger side.
                Metric::Io | Metric::Net => l.a.number().unwrap_or(0.0).max(l.b.number().unwrap_or(0.0)),
            }
        } else {
            let same = lines.iter().filter(|o| o.row.key.is_some() && o.row.metric == l.row.metric);
            same.filter_map(Line::change).map(f32::abs).fold(0.0, f32::max)
        };
        if let Some(l) = lines.get_mut(i) {
            l.max = max;
        }
    }
    let machine = lines.iter().take_while(|l| l.row.key.is_none()).count();
    let mut items = vec![Item::Heading(key("Whole machine"))];
    items.extend((0..machine).map(Item::Row));
    items.push(Item::Heading(key("Apps that changed")));
    if machine == lines.len() {
        items.push(Item::NoApps);
    }
    items.extend((machine..lines.len()).map(Item::Row));
    Cache { key: id, lines, items }
}

/// CPU of the whole machine is a % of all cores, CPU of an app a % of one core: the label has to say so, or the app
/// seems to exceed the whole machine.
fn metric_name(m: Metric, app: bool) -> &'static str {
    match m {
        Metric::Cpu if app => key("CPU/core"),
        Metric::Cpu => key("CPU, all cores"),
        Metric::Mem => key("RAM"),
        Metric::Swap => key("Swap"),
        Metric::Io => key("Disk"),
        Metric::Net => key("Network"),
        Metric::Gpu => key("GPU"),
    }
}

fn format(m: Metric, v: f32) -> String {
    match m {
        Metric::Cpu | Metric::Gpu => theme::pct(v),
        Metric::Mem | Metric::Swap => theme::bytes(v.max(0.0) as u64),
        Metric::Io | Metric::Net => theme::rate(v),
    }
}

/// The moment being viewed: the cursor, or the newest tick when live.
fn here(sel: &Sel, hist: &History) -> Option<u64> {
    sel.cursor.or_else(|| hist.live().map(|s| s.seq))
}

/// A flat button at an exact place; `hint` is the tooltip on hover.
fn button(ui: &mut Ui, rect: Rect, text: &str, enabled: bool, hint: Option<&str>) -> bool {
    let label = egui::Button::new(theme::rich(text, Face::Text, 13.0, primary()));
    let res = ui.add_enabled_ui(enabled, |ui| ui.put(rect, label)).inner;
    let res = match hint {
        Some(k) => res.on_hover_text(trf("Key {key}. Press ? to see all shortcuts.", &[("key", &k)])),
        None => res,
    };
    res.clicked()
}

fn button_width(ui: &Ui, text: &str) -> f32 {
    galley(ui, text, Face::Text, 13.0, primary(), f32::INFINITY).size().x + 24.0
}

/// The A and B tags, the same as in the time column of the history column.
fn tag(ui: &Ui, at: egui::Pos2, name: &str) {
    let rect = Rect::from_min_size(at, vec2(18.0, 18.0));
    ui.painter().rect_filled(rect, theme::ROUND, primary());
    let g = galley(ui, name, Face::NumStrong, 12.0, canvas(), f32::INFINITY);
    ui.painter().galley(Align2::CENTER_CENTER.anchor_size(rect.center(), g.size()).min, g, canvas());
}

impl Compare {
    /// Draws the tab in the area of `ui`. Returns the app's key when the user clicks a row.
    pub fn show(&mut self, ui: &mut Ui, hist: &History, sel: &mut Sel) -> Option<Str> {
        let area = ui.max_rect();
        let live = hist.live()?;
        let a = sel.a.and_then(|q| hist.at_seq(q));
        let b = sel.b.and_then(|q| hist.at_seq(q));
        let before = (sel.a, sel.b);

        let mid = area.center().x.round();
        // On a low tab (640x480 window) each mark gets one row, which leaves room for the table.
        let low = area.height() < LOW;
        let sides_h = match area.width() / 2.0 < TIGHT {
            _ if low => LOW_SIDES_H,
            true => SIDES_H + LINE_H,
            false => SIDES_H,
        };
        let sides = [
            Rect::from_min_max(area.min, pos2(mid, area.top() + sides_h)),
            Rect::from_min_max(pos2(mid, area.top()), pos2(area.right(), area.top() + sides_h)),
        ];
        if self.side(ui, sides[0], "A", a, false, low) {
            sel.a = here(sel, hist);
        }
        if self.side(ui, sides[1], "B", b.or(Some(live)), b.is_none(), low) {
            sel.b = here(sel, hist);
        }
        vline(ui, mid, Rangef::new(area.top() + 8.0, area.top() + sides_h - 8.0));
        hline(ui, area.x_range(), area.top() + sides_h);

        // Middle row: distance, swap, clear.
        let y = area.top() + sides_h + BETWEEN_H / 2.0;
        if let Some(a) = a {
            let other = b.unwrap_or(live);
            let apart = a.wall.abs_diff(other.wall);
            let d = theme::dur(apart as f64);
            let text = if other.seq < a.seq {
                trf("{d} apart, B is earlier than A", &[("d", &d)])
            } else {
                trf("{d} apart", &[("d", &d)])
            };
            let g = galley(ui, &text, Face::Strong, 13.0, primary(), area.width() / 2.0);
            put(ui, pos2(area.left() + 12.0, y), Align2::LEFT_CENTER, g);
        }
        let mut right = area.right() - 12.0;
        for (text, enabled, swap) in
            [(tr("Clear"), sel.a.is_some() || sel.b.is_some(), false), (tr("Swap A and B"), sel.a.is_some(), true)]
        {
            let w = button_width(ui, text);
            let rect = Rect::from_min_size(pos2(right - w, y - 12.0), vec2(w, 24.0));
            if button(ui, rect, text, enabled, None) {
                (sel.a, sel.b) = if swap { (sel.b.or(Some(live.seq)), sel.a) } else { (None, None) };
            }
            right -= w + 8.0;
        }
        hline(ui, area.x_range(), area.top() + sides_h + BETWEEN_H);
        if (sel.a, sel.b) != before {
            // The timeline was already drawn before this frame.
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(1));
        }

        let body = Rect::from_min_max(pos2(area.left(), area.top() + sides_h + BETWEEN_H + 1.0), area.max);
        let Some(a) = a else {
            let text =
                tr("Click a moment on the timeline or press ←, then press Set A here to see what changed since.");
            let mut job = theme::job(text, Face::Text, 15.0, muted());
            job.wrap.max_width = (body.width() - 48.0).min(440.0);
            job.halign = egui::Align::Center;
            let g = ui.painter().layout_job(job);
            // With centered text the galley's origin is in the middle of the row.
            let rect = Align2::CENTER_TOP.anchor_size(pos2(body.center().x, body.top() + 40.0), g.size());
            ui.put(rect, egui::Label::new(g).selectable(false));
            return None;
        };
        let (b, is_live) = b.map_or((live, true), |b| (b, false));
        let key = (a.seq, b.seq, is_live);
        if self.cache.as_ref().is_none_or(|c| c.key != key) {
            self.cache = Some(build(a, b, key));
            #[cfg(test)]
            {
                self.builds += 1;
            }
        }
        let viewed = sel.cursor.and_then(|q| hist.at_seq(q)).unwrap_or(live);
        self.table(ui, body, viewed)
    }

    /// One mark's half of the top of the page. Returns `true` when the button that sets the mark is clicked.
    /// `low`: a single row, the time and the button that sets the mark; the verdict then gives its room to the table.
    fn side(&self, ui: &mut Ui, rect: Rect, name: &str, snap: Option<&Snapshot>, is_live: bool, low: bool) -> bool {
        let (left, width) = (rect.left() + 12.0, rect.width() - 24.0);
        let mid = rect.top() + 20.0;
        let clock_size = if low { 15.0 } else { 20.0 };
        tag(ui, pos2(left, mid - 9.0), name);
        let mut x = left + 28.0;
        if is_live {
            let g = galley(ui, tr("Live"), Face::Strong, 15.0, primary(), width - 28.0);
            x = put(ui, pos2(x, mid), Align2::LEFT_CENTER, g).right() + 8.0;
        }
        match snap {
            Some(s) => {
                let g = galley(ui, &theme::clock(s.wall), Face::Num, clock_size, primary(), f32::INFINITY);
                put(ui, pos2(x, mid), Align2::LEFT_CENTER, g);
            }
            None => {
                let g = galley(ui, tr("not set"), Face::Text, 15.0, muted(), width - 28.0);
                put(ui, pos2(x, mid), Align2::LEFT_CENTER, g);
            }
        }
        match snap {
            Some(s) if !low => {
                let v = &s.verdict;
                let (level, line) = if v.line.is_empty() {
                    (Level::Note, tr("Sampling.").to_owned())
                } else {
                    (v.level, v.line.to_string())
                };
                let ink = if level == Level::Crit { theme::danger() } else { primary() };
                shape(ui.painter(), pos2(left + 9.0, rect.top() + 46.0), level, ink, 0.6);
                let mut job = theme::job(&line, Face::Text, 13.0, primary());
                job.wrap.max_width = width - 28.0;
                job.wrap.max_rows = if rect.width() < TIGHT { 3 } else { 2 };
                let g = ui.painter().layout_job(job);
                put(ui, pos2(left + 28.0, rect.top() + 38.0), Align2::LEFT_TOP, g);
            }
            _ => {}
        }
        let text = if name == "A" { tr("Set A here") } else { tr("Set B here") };
        let w = button_width(ui, text).min(width - 28.0);
        let at = if low { pos2(left + width - w, mid - 12.0) } else { pos2(left + 28.0, rect.bottom() - 30.0) };
        let area = Rect::from_min_size(at, vec2(w, 24.0));
        button(ui, area, text, true, Some(name))
    }

    fn table(&self, ui: &mut Ui, list: Rect, viewed: &Snapshot) -> Option<Str> {
        let cache = self.cache.as_ref()?;
        let x = Rangef::new(list.left() + 4.0, list.right() - 8.0);
        let cols = layout(&COLS, x, NAME_MIN, None);
        let head_y = list.top() + HEAD / 2.0;
        for (c, x) in &cols {
            let title = match c.key {
                Col::A | Col::B => c.title,
                Col::Bar => continue,
                _ => tr(c.title),
            };
            let g = galley(ui, title, Face::Text, 12.0, muted(), x.span());
            cell(ui, *x, head_y, c.right, g);
        }
        hline(ui, x, list.top() + HEAD - 1.0);

        let body = Rect::from_min_max(pos2(list.left(), list.top() + HEAD), list.max);
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(body));
        child.set_clip_rect(body.intersect(ui.clip_rect()));
        child.spacing_mut().item_spacing = vec2(0.0, 0.0);
        let mut clicked = None;
        egui::ScrollArea::vertical().id_salt("mach-compare").auto_shrink(false).show_rows(
            &mut child,
            ROW,
            cache.items.len(),
            |ui, range| {
                for item in cache.items.get(range).unwrap_or_default() {
                    let (_, rect) = ui.allocate_space(vec2(ui.available_width(), ROW));
                    let first = Rangef::new(x.min, x.max);
                    match item {
                        Item::Heading(title) => {
                            let g = galley(ui, tr(title), Face::Strong, 13.0, primary(), first.span());
                            let at =
                                Align2::LEFT_CENTER.anchor_size(pos2(first.min + 4.0, rect.center().y + 2.0), g.size());
                            ui.put(at, egui::Label::new(g).selectable(false));
                        }
                        Item::NoApps => {
                            let g =
                                galley(ui, tr("No app changed noticeably."), Face::Text, 13.0, muted(), first.span());
                            let at = Align2::LEFT_CENTER.anchor_size(pos2(first.min + 4.0, rect.center().y), g.size());
                            ui.put(at, egui::Label::new(g).selectable(false));
                        }
                        Item::Row(i) => {
                            let Some(line) = cache.lines.get(*i) else { continue };
                            if let Some(key) = row(ui, rect, &cols, line, *i, viewed) {
                                clicked = Some(key);
                            }
                        }
                    }
                }
            },
        );
        clicked
    }
}

fn row(
    ui: &mut Ui,
    rect: Rect,
    cols: &[(&Column<Col>, Rangef)],
    line: &Line,
    index: usize,
    viewed: &Snapshot,
) -> Option<Str> {
    let metric = line.row.metric;
    let name = match &line.row.key {
        Some(key) => display_name(key, &line.row.name).to_string(),
        None => tr(metric_name(metric, false)).to_owned(),
    };
    let side = |v: Val, which: &str| match v {
        Val::Is(v) => (format(metric, v), Face::Num, primary()),
        Val::Stopped => (tr("not running").to_owned(), Face::Text, muted()),
        Val::Outside => (trf("outside top at {side}", &[("side", &which)]), Face::Text, muted()),
        Val::Unknown => ("–".to_owned(), Face::Num, muted()),
    };
    let (a, b) = (side(line.a, "A"), side(line.b, "B"));
    let change = line.change();
    // A difference that rounds to 0 carries no sign.
    let shown = match change {
        Some(d) if format(metric, d.abs()) != format(metric, 0.0) => {
            let sign = if d > 0.0 { '+' } else { '−' };
            (format!("{sign}{}", format(metric, d.abs())), if d > 0.0 { accent() } else { muted() })
        }
        Some(_) => ("0".to_owned(), muted()),
        None => ("–".to_owned(), muted()),
    };

    let target = line.row.key.as_ref().filter(|key| viewed.apps.iter().any(|a| a.key == **key));
    let sense = if target.is_some() { Sense::click() } else { Sense::hover() };
    let res = ui.interact(rect, Id::unique(("mach-diff", index)), sense);
    res.widget_info(|| {
        let what = tr(metric_name(metric, line.row.key.is_some()));
        let label = format!("{name}, {what}: A {}, B {}, {}", a.0, b.0, shown.0);
        egui::WidgetInfo::labeled(egui::Role::Button, target.is_some(), label)
    });
    row_background(ui, rect, false, target.is_some() && res.hovered());

    for (c, x) in cols {
        let mid = rect.center().y;
        let text = |ui: &Ui, s: &str, face: Face, color: Color32| {
            let g = galley(ui, s, face, 13.0, color, x.span() - 8.0);
            cell(ui, *x, mid, c.right, g);
        };
        match c.key {
            Col::Name => text(ui, &name, Face::Text, primary()),
            Col::Measure if line.row.key.is_some() => text(ui, tr(metric_name(metric, true)), Face::Text, muted()),
            Col::Measure => {}
            Col::A => text(ui, &a.0, a.1, a.2),
            Col::B => text(ui, &b.0, b.1, b.2),
            Col::Change => text(ui, &shown.0, Face::NumStrong, shown.1),
            Col::Bar => bar(ui, x.shrink(8.0), mid, change, line.max),
        }
    }
    let gone = line.row.key.is_some() && target.is_none();
    let clicked = res.clicked();
    if gone && res.hovered() {
        res.on_hover_text_at_pointer(tr("Not in the moment being viewed."));
    }
    target.filter(|_| clicked).cloned()
}

/// Diverging bar: an increase goes right in the accent color, a decrease goes left in the muted color.
fn bar(ui: &Ui, x: Rangef, mid: f32, change: Option<f32>, max: f32) {
    let c = x.center().round();
    ui.painter().vline(c, mid - ROW / 2.0..=mid + ROW / 2.0, egui::Stroke::new(1.0, rule()));
    let Some(d) = change.filter(|d| *d != 0.0 && max > 0.0) else { return };
    let w = ((d.abs() / max).min(1.0) * x.span() / 2.0).max(1.0);
    let (from, to, ink) = if d > 0.0 { (c, c + w, accent()) } else { (c - w, c, muted()) };
    ui.painter().rect_filled(Rect::from_min_max(pos2(from, mid - 5.0), pos2(to, mid + 5.0)), 0.0, ink);
}
