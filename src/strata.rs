//! The history column on the left: time runs vertically with the present at the top, one column per core and per
//! resource.
//! Contract: docs/PLAN.md sections 3.2, 7.4, 7.5, 7.6.

mod marks;
mod pulse;

use crate::history::History;
use crate::i18n::{key, lang, tr, trf};
use crate::model::{CoreKind, Gpu, LINUX, Level, NetKind, Proc, Snapshot};
use crate::theme::{self, Face, Res, accent, canvas, caution, danger, hue, mix, muted, panel, primary, rule};
use crate::ui::galley;
use eframe::egui::{
    self, Align2, Color32, ColorImage, Mesh, Painter, Pos2, Rangef, Rect, Sense, Shape, Stroke, StrokeKind,
    TextureHandle, TextureOptions, Tooltip, Vec2, WidgetInfo, accesskit::Role, pos2, vec2,
};

/// The selected moments, as `Snapshot.seq` values. `cursor = None` means viewing live.
#[derive(Default)]
pub struct Sel {
    pub cursor: Option<u64>,
    pub a: Option<u64>,
    pub b: Option<u64>,
}

impl Sel {
    /// A cursor or mark that fell out of the ring buffer is dropped, so it does not point at nothing.
    pub fn prune(&mut self, hist: &History) {
        for seq in [&mut self.cursor, &mut self.a, &mut self.b] {
            if seq.is_some_and(|q| hist.at_seq(q).is_none()) {
                *seq = None;
            }
        }
    }
}

/// Zoom levels: (PHYSICAL pixels per row, snapshots per row). Rows are always whole pixels so edges stay sharp.
const ZOOMS: [(u32, u64); 6] = [(8, 1), (4, 1), (2, 1), (1, 1), (1, 2), (1, 5)];
/// 2 px per tick: at 1 px per tick thin layers turn into noise. A still short history picks a larger level itself.
const DEFAULT_ZOOM: usize = 2;

const HEAD_H: f32 = 64.0;
const SURFACE_H: f32 = 56.0;
const BAR_H: f32 = 48.0;
const WIDE_FROM: f32 = 560.0;
/// The cores' part is no wider than this, the rest is shared by the five resource columns.
const CORES_MAX: f32 = 448.0;
const MIB: f32 = (1u32 << 20) as f32;

/// The visible part of the depth axis. Row `r` is seq group `g0 - r`, anchored exactly like `History::core_rows`.
#[derive(Clone, Copy)]
struct View {
    g0: u64,
    per: u64,
    px: u32,
    newest: u64,
    oldest: u64,
}

impl View {
    fn row_at(&self, dy: f32, ppp: f32) -> u64 {
        ((dy * ppp).max(0.0) / self.px as f32) as u64
    }

    /// The newest snapshot of the row; `None` when the row is outside the data.
    fn seq_of_row(&self, row: u64) -> Option<u64> {
        let g = self.g0.checked_sub(row)?;
        (g >= self.oldest / self.per).then(|| (g * self.per + self.per - 1).clamp(self.oldest, self.newest))
    }

    fn row_of(&self, seq: u64) -> Option<u64> {
        self.g0.checked_sub(seq / self.per)
    }

    /// The snapshots that belong to one row.
    fn group<'a>(&self, hist: &'a History, row: u64) -> impl Iterator<Item = &'a Snapshot> {
        let end = self.seq_of_row(row);
        let start = end.map(|e| (e / self.per * self.per).max(self.oldest));
        start.zip(end).into_iter().flat_map(|(a, b)| a..=b).filter_map(|q| hist.at_seq(q))
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Track {
    Mem,
    Gpu,
    Disk,
    Net,
    Wait,
}

/// Drawing order: two neighboring colors can always be told apart by color blind people (see `theme::Res`).
const TRACKS: &[Track] = if LINUX {
    &[Track::Mem, Track::Gpu, Track::Disk, Track::Net, Track::Wait]
} else {
    &[Track::Mem, Track::Gpu, Track::Disk, Track::Net]
};

impl Track {
    /// Short name at the head of a narrow column.
    fn name(self) -> &'static str {
        match self {
            Track::Mem => key("Mem"),
            Track::Gpu => key("GPU"),
            Track::Disk => key("Disk"),
            Track::Net => key("Net"),
            Track::Wait => key("Wait"),
        }
    }

    /// Full name, for tooltips and screen readers.
    fn full_name(self) -> &'static str {
        match self {
            Track::Mem => key("Memory"),
            Track::Gpu => key("GPU"),
            Track::Disk => key("Disk"),
            Track::Net => key("Network"),
            Track::Wait => key("Waiting"),
        }
    }

    /// The column's resource. Waiting is not a resource so it has no color of its own.
    fn res(self) -> Option<Res> {
        match self {
            Track::Mem => Some(Res::Mem),
            Track::Gpu => Some(Res::Gpu),
            Track::Disk => Some(Res::Disk),
            Track::Net => Some(Res::Net),
            Track::Wait => None,
        }
    }

    fn ink(self) -> Color32 {
        self.res().map_or_else(muted, hue)
    }
}

struct Group {
    x: f32,
    first: usize,
    n: usize,
    kind: CoreKind,
}

/// Horizontal position of every column, in points but with edges on whole physical pixels.
struct Plan {
    rect: Rect,
    ppp: f32,
    wide: bool,
    groups: Vec<Group>,
    pitch: f32, // width of one core
    cell: f32,  // pitch minus the gap; equal to pitch when cells are too narrow
    tracks: Vec<(Track, f32, f32)>,
    right: f32,
}

impl Plan {
    fn new(rect: Rect, kinds: &[CoreKind], ppp: f32) -> Self {
        let snap = |v: f32| (v * ppp).round() / ppp;
        let rect = Rect::from_min_max(pos2(snap(rect.min.x), snap(rect.min.y)), rect.max);
        let wide = rect.width() >= WIDE_FROM;
        // Time column, gap between the two core groups, gap before the first resource column, minimum resource column
        // step, right margin.
        let (time_w, gap, before, least, edge) =
            if wide { (56.0, 8.0, 10.0, 43.0, 6.0) } else { (44.0, 4.0, 6.0, 30.0, 3.0) };

        // A group is a run of cores of the same kind. More than two runs count as one group, to avoid fragments.
        let mut runs: Vec<(usize, usize, CoreKind)> = Vec::new();
        for (i, &k) in kinds.iter().enumerate() {
            match runs.last_mut() {
                Some(r) if r.2 == k => r.1 += 1,
                _ => runs.push((i, 1, k)),
            }
        }
        if runs.len() > 2 {
            runs = vec![(0, kinds.len(), CoreKind::Plain)];
        }
        let n = kinds.len().max(1) as f32;
        let count = TRACKS.len() as f32;
        let room = rect.width() - time_w - before - gap * runs.len().saturating_sub(1) as f32 - edge;
        let cores_px = (room - least * count).clamp(0.0, CORES_MAX) * ppp;
        let pitch_px = if cores_px >= n { (cores_px / n).floor() } else { cores_px / n };
        let pitch = pitch_px / ppp;
        let cell = if pitch_px >= 4.0 { (pitch_px - 1.0) / ppp } else { pitch };

        let mut x = snap(rect.min.x + time_w);
        let groups: Vec<Group> = runs
            .into_iter()
            .map(|(first, n, kind)| {
                let g = Group { x, first, n, kind };
                x = snap(x + n as f32 * pitch + gap);
                g
            })
            .collect();
        // Core widths are rounded down, so there is space left over: the resource columns share it.
        let step = ((room - n * pitch) / count).clamp(0.0, 64.0);
        let mut tx = snap(x - gap + before);
        let tracks: Vec<_> = TRACKS
            .iter()
            .map(|&t| {
                let col = (t, tx, snap((step - if wide { 5.0 } else { 3.0 }).max(ppp.recip())));
                tx = snap(tx + step);
                col
            })
            .collect();
        let right = tracks.last().map_or(tx, |t| t.1 + t.2);
        Self { rect, ppp, wide, groups, pitch, cell, tracks, right }
    }

    /// Horizontal extent of the whole core block.
    fn cores(&self) -> Rangef {
        let (a, b) = (self.groups.first(), self.groups.last());
        let none = Rangef::point(self.tracks[0].1);
        a.zip(b).map_or(none, |(a, b)| Rangef::new(a.x, b.x + self.width(b)))
    }

    /// Every column with a background: the core groups, then the resource columns.
    fn cols(&self) -> impl Iterator<Item = Rangef> + '_ {
        let groups = self.groups.iter().map(|g| Rangef::new(g.x, g.x + self.width(g)));
        groups.chain(self.tracks.iter().map(|t| Rangef::new(t.1, t.1 + t.2)))
    }

    fn hit(&self, x: f32) -> Option<Hit> {
        self.core_at(x).map(Hit::Core).or_else(|| self.track_at(x).map(Hit::Track))
    }

    fn surface_top(&self) -> f32 {
        self.rect.top() + HEAD_H
    }

    /// Ground: row 0 starts here.
    fn body_top(&self) -> f32 {
        ((self.surface_top() + SURFACE_H) * self.ppp).round() / self.ppp
    }

    fn width(&self, g: &Group) -> f32 {
        (g.n as f32 - 1.0).max(0.0) * self.pitch + self.cell
    }

    fn core_at(&self, x: f32) -> Option<usize> {
        self.groups.iter().find_map(|g| {
            let i = ((x - g.x) / self.pitch).floor();
            (i >= 0.0 && i < g.n as f32).then(|| g.first + i as usize)
        })
    }

    fn track_at(&self, x: f32) -> Option<Track> {
        self.tracks.iter().find(|t| x >= t.1 && x < t.1 + t.2).map(|t| t.0)
    }

    fn px(&self) -> f32 {
        1.0 / self.ppp
    }
}

#[derive(PartialEq, Clone, Copy)]
struct Key {
    newest: u64,
    g0: u64,
    zoom: usize,
    rect: Rect,
    ppp: f32,
    lang: &'static str,
    dark: bool,
}

/// Everything in the strata part; only rebuilt when `Key` changes.
struct Cache {
    key: Key,
    under: Vec<Shape>,  // column backgrounds, stay still
    shapes: Vec<Shape>, // data: slides when a new row arrives
    over: Vec<Shape>,   // core group frames, stay still
    labels: Vec<(f32, String)>,
    events: Vec<marks::Event>,
    max: [f32; 2], // scales of Disk and Network, bytes/second
    filled: f32,   // bottom of the part that has data
    textures: [TextureHandle; 2],
}

pub struct Strata {
    /// Allows motion. Off by default: only the real app turns it on, so tests always see the final state.
    pub motion: bool,
    /// The live `seq` at the previous draw, and when the running beat started (on egui's clock, in seconds).
    seen: Option<u64>,
    beat: Option<f64>,
    /// Whether the first draw with data has happened, and when the opening animation started if it is running.
    opened: bool,
    reveal: Option<f64>,
    zoom: usize,
    chosen: bool,     // the user adjusted the zoom; until then it follows the history length
    top: Option<u64>, // seq of the top row; None = follow the present
    last_cursor: Option<u64>,
    last_rows: u64, // rows that fit on screen in the previous frame
    scroll_acc: f32,
    zoom_acc: f32,
    cache: Option<Cache>,
    #[cfg(test)]
    builds: u32,
}

impl Default for Strata {
    fn default() -> Self {
        Self {
            motion: false,
            seen: None,
            beat: None,
            opened: false,
            reveal: None,
            zoom: DEFAULT_ZOOM,
            chosen: false,
            top: None,
            last_cursor: None,
            last_rows: 0,
            scroll_acc: 0.0,
            zoom_acc: 0.0,
            cache: None,
            #[cfg(test)]
            builds: 0,
        }
    }
}

/// The most zoomed in level at which `span` ticks still fit in `room` physical pixels, never below the default.
/// This way, one minute after opening the app the chart already fills a good part, not a thin streak.
fn auto_zoom(span: u64, room: f32) -> usize {
    (0..DEFAULT_ZOOM).find(|&z| (span * u64::from(ZOOMS[z].0)) as f32 <= room).unwrap_or(DEFAULT_ZOOM)
}

/// Turns the matrix of `History::core_rows` into an `ncpu × rows` image. 255 (gap) and missing cells stay panel.
pub fn cells_to_image(cells: &[u8], ncpu: usize, rows: usize) -> ColorImage {
    let size = [ncpu.max(1), rows.max(1)];
    let pixels = (0..size[0] * size[1])
        .map(|i| match cells.get(i) {
            Some(&v) if v < 255 && ncpu > 0 => theme::ramp(f32::from(v) / 254.0),
            _ => panel(),
        })
        .collect();
    ColorImage::new(size, pixels)
}

fn mem_pct(s: &Snapshot) -> f32 {
    let m = &s.sys.mem;
    if m.total == 0 { 0.0 } else { m.total.saturating_sub(m.avail) as f32 / m.total as f32 * 100.0 }
}

fn disk(s: &Snapshot) -> (f32, f32) {
    s.sys.disk_io()
}

fn net(s: &Snapshot) -> (f32, f32) {
    s.sys.nets.iter().filter(|n| n.kind == NetKind::Phys).fold((0.0, 0.0), |a, n| (a.0 + n.rx, a.1 + n.tx))
}

/// In place of the load of a GPU without one. Only Linux can tell that a card sleeps.
pub const NO_LOAD: &str = if LINUX { key("asleep") } else { key("not measured") };

/// Load of the busiest awake card. `None` when every card is asleep: a sleeping card has no number, it is not 0%.
fn gpu(s: &Snapshot) -> Option<f32> {
    let gpus = &s.sys.gpus;
    let awake = gpus.iter().filter(|g| !g.asleep).map(|g| g.util).reduce(f32::max);
    awake.or_else(|| gpus.is_empty().then_some(0.0))
}

fn wait(s: &Snapshot) -> [f32; 3] {
    [s.sys.psi.cpu.some10, s.sys.psi.mem.some10, s.sys.psi.io.some10]
}

/// Ink strength of the Wait column: from 50% of the time spent waiting upward it is at full strength.
fn wait_ink(some10: f32) -> f32 {
    // Square root: a few percent of waiting must already be visible.
    if some10.is_finite() { (some10 / 50.0).clamp(0.0, 1.0).sqrt() } else { 0.0 }
}

/// A number in 0..1, NaN becomes 0.
fn unit(v: f32) -> f32 {
    if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 }
}

/// Disk and Network are drawn by square root: one 1 GiB/s write must not flatten the other ten minutes into a line.
fn burst(v: f32) -> f32 {
    unit(v).sqrt()
}

/// A rate in at most 4 characters for a narrow column: "0", "850K", "4.2M", "12M".
fn short(bps: f32) -> String {
    let mut v = if bps.is_finite() { bps.max(0.0) / 1024.0 } else { 0.0 };
    if v < 0.5 {
        return "0".into();
    }
    let mut unit = "K";
    for next in ["M", "G", "T"] {
        if v < 999.5 {
            break;
        }
        v /= 1024.0;
        unit = next;
    }
    if unit != "K" && v < 9.95 { format!("{}{unit}", theme::num(v.into(), 1)) } else { format!("{v:.0}{unit}") }
}

/// A "nice" ceiling of 1, 2, 5 × 10ⁿ MiB/s. The 1 MiB/s floor keeps a few KiB of noise from filling the column.
fn nice_max(bps: f32) -> f32 {
    let v = if bps.is_finite() { bps / MIB } else { 0.0 };
    let mut base = 1.0;
    loop {
        for k in [1.0, 2.0, 5.0] {
            // From 1000 MiB up, move to the GiB step.
            let top = if base * k >= 1000.0 { base * k * 1.024 } else { base * k };
            if top >= v || base > 1e6 {
                return top * MIB;
            }
        }
        base *= 10.0;
    }
}

fn pct0(v: f32) -> String {
    format!("{:.0}%", unit(v / 100.0) * 100.0)
}

fn text(p: &Painter, at: Pos2, align: Align2, s: &str, face: Face, size: f32, color: Color32) -> Rect {
    let galley = p.layout_job(theme::job(s, face, size, color));
    let rect = align.anchor_size(at, galley.size());
    p.galley(rect.min, galley, color);
    rect
}

/// 45° hatching in the rule color on the panel background, for a gap.
fn hatch(rect: Rect, out: &mut Vec<Shape>) {
    out.push(Shape::rect_filled(rect, 0.0, panel()));
    let (step, h) = (6.0, rect.height());
    let mut x = rect.left() - h;
    while x < rect.right() {
        // Clipped to the rect by hand: a list of shapes carries no clip of its own.
        let t0 = ((rect.left() - x) / h).max(0.0);
        let t1 = ((rect.right() - x) / h).min(1.0);
        if t1 > t0 {
            let at = |t: f32| pos2(x + t * h, rect.bottom() - t * h);
            out.push(Shape::line_segment([at(t0), at(t1)], Stroke::new(1.0, rule())));
        }
        x += step;
    }
}

/// The area between the axis `base` and the line `pts`, as a triangle strip because this polygon is concave.
fn area(base: f32, pts: &[Pos2], color: Color32) -> Shape {
    let mut mesh = Mesh::default();
    for p in pts {
        mesh.colored_vertex(pos2(base, p.y), color);
        mesh.colored_vertex(*p, color);
    }
    for i in 1..pts.len() as u32 {
        let v = 2 * i;
        mesh.add_triangle(v - 2, v - 1, v);
        mesh.add_triangle(v - 1, v + 1, v);
    }
    Shape::mesh(mesh)
}

/// The runs `[a, b)` of consecutive values in `0..n` that satisfy `on`.
fn runs(n: usize, on: impl Fn(usize) -> bool) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    for i in (0..n).filter(|&i| on(i)) {
        match out.last_mut() {
            Some(last) if last.1 == i => last.1 += 1,
            _ => out.push((i, i + 1)),
        }
    }
    out
}

fn build(ctx: &egui::Context, hist: &History, plan: &Plan, view: View, key: Key, old: Option<Cache>) -> Cache {
    let ppp = plan.ppp;
    let top = plan.body_top();
    let px = view.px as f32 / ppp;
    let bottom = plan.rect.bottom();
    let rows = (((bottom - top) * ppp / view.px as f32).ceil().max(0.0)) as usize;
    let back0 = view.newest.saturating_sub(view.g0 * view.per + view.per - 1) as usize;
    let per = view.per as usize;
    let mut cells = Vec::new();
    // The heatmap and tracks build one extra row hidden below the window, so sliding by a row leaves no hole there.
    let ncpu = hist.core_rows(back0, rows + 1, per, &mut cells);
    let heat_rows = cells.len().checked_div(ncpu).unwrap_or(0);
    let heat = cells_to_image(&cells, ncpu, heat_rows);
    let gap_below = ncpu > 0 && cells.get(rows * ncpu) == Some(&255);
    cells.truncate(rows * ncpu);
    let filled = cells.len().checked_div(ncpu).unwrap_or(0);
    let y = |r: usize| top + r as f32 * px;
    let end = y(filled).min(bottom);
    let body = Rect::from_min_max(pos2(plan.rect.left(), top), pos2(plan.right, bottom));
    let (mut under, mut shapes, mut over) = (Vec::new(), Vec::new(), Vec::new());

    let series = |f: &dyn Fn(&Snapshot) -> f32| {
        let mut out = Vec::new();
        hist.series(f, back0, rows + 1, per, &mut out);
        out
    };
    let waits = [0, 1, 2].map(|i| series(&|s| wait(s)[i]));
    let n = waits[0].len();
    let wait_h = n as f32 * px;
    let ink = |i: usize| {
        let v = waits[i % 3].get(i / 3).copied().unwrap_or(0.0);
        mix(panel(), primary(), 0.85 * wait_ink(v))
    };
    let waits = ColorImage::new([3, n.max(1)], (0..3 * n.max(1)).map(ink).collect());
    let [heat_tex, wait_tex] = match old {
        Some(c) => {
            let mut t = c.textures;
            t[0].set(heat, TextureOptions::NEAREST);
            t[1].set(waits, TextureOptions::NEAREST);
            t
        }
        None => [
            ctx.load_texture("strata-cores", heat, TextureOptions::NEAREST),
            ctx.load_texture("strata-wait", waits, TextureOptions::NEAREST),
        ],
    };

    // Columns without data yet and resource column backgrounds are all panel.
    for x in plan.cols() {
        under.push(Shape::rect_filled(Rect::from_x_y_ranges(x, top..=bottom), 0.0, panel()));
    }

    let data_h = filled as f32 * px;
    for g in &plan.groups {
        if filled == 0 || ncpu == 0 {
            break;
        }
        let rect = Rect::from_min_size(pos2(g.x, top), vec2(g.n as f32 * plan.pitch, heat_rows as f32 * px));
        let uv = Rect::from_min_max(
            pos2(g.first as f32 / ncpu as f32, 0.0),
            pos2((g.first + g.n) as f32 / ncpu as f32, 1.0),
        );
        let mut mesh = Mesh::with_texture(heat_tex.id());
        mesh.add_rect_with_uv(rect, uv, Color32::WHITE);
        shapes.push(Shape::mesh(mesh));
        if plan.cell < plan.pitch {
            for i in 0..g.n {
                let x = g.x + i as f32 * plan.pitch + plan.cell;
                let line = Rect::from_min_size(pos2(x, top), vec2(plan.px(), data_h));
                shapes.push(Shape::rect_filled(line, 0.0, canvas()));
            }
        }
    }

    // Throttle streak: the gap left of the core turns caution and takes 1 px of the cell, so it hides no cell data.
    // One shape per unbroken run, because shapes are tessellated again on every frame.
    if plan.cell >= 4.0 {
        let mut hot = vec![false; filled * ncpu];
        for (r, row) in hot.chunks_mut(ncpu.max(1)).enumerate() {
            for s in view.group(hist, r as u64).filter(|s| !s.gap) {
                for (h, c) in row.iter_mut().zip(&s.sys.cpu.cores) {
                    *h |= c.throttled;
                }
            }
        }
        for g in &plan.groups {
            for i in 0..g.n {
                let core = g.first + i;
                let x = g.x + i as f32 * plan.pitch - plan.px();
                for (a, b) in runs(filled, |r| hot.get(r * ncpu + core) == Some(&true)) {
                    let mark = Rect::from_min_max(pos2(x, y(a)), pos2(x + 2.0 * plan.px(), y(b)));
                    shapes.push(Shape::rect_filled(mark, 0.0, caution()));
                }
            }
        }
    }

    let mem = series(&mem_pct);
    // Negative means "every card asleep" for the whole row: the line breaks there. In a row with an awake tick,
    // max takes the real number.
    let gpus = series(&|s| gpu(s).unwrap_or(-1.0));
    let dr = series(&|s| disk(s).0);
    let dw = series(&|s| disk(s).1);
    let rx = series(&|s| net(s).0);
    let tx = series(&|s| net(s).1);
    // The scale follows the sum of both directions, since the head of the track shows the sum too: "256M" cannot sit
    // on a "≤200M" scale.
    let peak = |a: &[f32], b: &[f32]| nice_max(a.iter().zip(b).take(filled).map(|(a, b)| a + b).fold(0.0, f32::max));
    let max = [peak(&dr, &dw), peak(&rx, &tx)];
    let gap_row = |r: usize| if r == rows { gap_below } else { ncpu > 0 && cells.get(r * ncpu) == Some(&255) };

    let no_gpu = hist.live().is_none_or(|s| s.sys.gpus.is_empty());
    for &(track, x, w) in &plan.tracks {
        // (axis, values 0..1 per row, maximum width with its sign)
        let sides: Vec<(f32, Vec<f32>, f32)> = match track {
            Track::Mem => vec![(x, mem.iter().map(|v| v / 100.0).collect(), w)],
            Track::Gpu if !no_gpu => vec![(x, gpus.iter().map(|v| v / 100.0).collect(), w)],
            Track::Disk | Track::Net => {
                let (a, b, m) = if track == Track::Disk { (&dr, &dw, max[0]) } else { (&rx, &tx, max[1]) };
                let mid = x + w / 2.0;
                shapes.push(Shape::rect_filled(
                    Rect::from_min_max(pos2(mid - plan.px() / 2.0, top), pos2(mid + plan.px() / 2.0, y(a.len()))),
                    0.0,
                    rule(),
                ));
                vec![
                    (mid, a.iter().map(|v| burst(v / m)).collect(), -w / 2.0),
                    (mid, b.iter().map(|v| burst(v / m)).collect(), w / 2.0),
                ]
            }
            Track::Wait => {
                // Three bands for CPU, RAM and disk, in the order of the letters C R D at the head of the column.
                for i in 0..3 {
                    let at = band(x, w, i, ppp);
                    let mut m = Mesh::with_texture(wait_tex.id());
                    let uv = Rect::from_min_max(pos2(i as f32 / 3.0, 0.0), pos2((i as f32 + 1.0) / 3.0, 1.0));
                    m.add_rect_with_uv(Rect::from_x_y_ranges(at, top..=top + wait_h), uv, Color32::WHITE);
                    shapes.push(Shape::mesh(m));
                }
                Vec::new()
            }
            Track::Gpu => Vec::new(),
        };
        for (base, values, span) in sides {
            // The line breaks at gap rows; each unbroken run is drawn separately.
            let mut pts: Vec<Pos2> = Vec::new();
            for r in 0..=values.len() {
                match values.get(r) {
                    Some(&v) if !gap_row(r) && v >= 0.0 => {
                        let xv = base + unit(v) * span;
                        // The hidden row becomes a step entirely below the bottom, so a still view looks exactly as
                        // without it.
                        let under = if r == rows { bottom + 2.0 } else { 0.0 };
                        if r == rows
                            && let Some(last) = pts.last().copied()
                        {
                            pts.push(pos2(last.x, y(r).max(under)));
                            pts.push(pos2(xv, y(r).max(under)));
                        }
                        if pts.is_empty() {
                            pts.push(pos2(xv, y(r)));
                        }
                        pts.push(pos2(xv, (y(r) + px / 2.0).max(under)));
                    }
                    _ => {
                        if let Some(last) = pts.last().copied() {
                            pts.push(pos2(last.x, y(r).max(last.y)));
                            shapes.push(area(base, &pts, mix(panel(), track.ink(), 0.38)));
                            shapes.push(Shape::line(std::mem::take(&mut pts), Stroke::new(1.5, track.ink())));
                        }
                    }
                }
            }
        }
    }

    // A gap covers both the core columns and the resource columns.
    for (a, b) in runs(filled, gap_row) {
        for x in plan.cols() {
            hatch(Rect::from_x_y_ranges(x, y(a)..=y(b).min(bottom)), &mut shapes);
        }
    }

    // Stripe beside the time column: one glance shows when the machine was in trouble.
    let bad = series(&|s| match s.verdict.level {
        Level::Warn => 1.0,
        Level::Crit => 2.0,
        _ => 0.0,
    });
    let bar = marks::tick_x(plan);
    for (level, ink) in [(1.0, caution()), (2.0, danger())] {
        for (a, b) in runs(bad.len(), |r| bad.get(r) == Some(&level)) {
            shapes.push(Shape::rect_filled(Rect::from_x_y_ranges(bar..=bar + 3.0, y(a)..=y(b)), 0.0, ink));
        }
    }

    for g in &plan.groups {
        // The frame only wraps the measured part; the space below is left for the "recording since" line.
        let frame = Rect::from_min_max(pos2(g.x, top), pos2(g.x + plan.width(g), end)).expand(plan.px());
        over.push(Shape::rect_stroke(frame, 0.0, Stroke::new(plan.px(), primary()), StrokeKind::Inside));
    }

    // Time labels: where the clock crosses a round boundary, so the labels drift with the layers.
    let secs_per_pt = view.per as f32 * ppp / view.px as f32;
    let step = [15, 30, 60, 120, 300, 600, 900, 1800, 3600]
        .into_iter()
        .find(|&s| s as f32 / secs_per_pt >= 60.0)
        .unwrap_or(3600);
    let wall = |r: usize| view.seq_of_row(r as u64).and_then(|q| hist.at_seq(q)).map(|s| s.wall);
    let mut labels: Vec<(f32, String)> = Vec::new();
    for r in 0..filled {
        let (Some(new), Some(old)) = (wall(r), wall(r + 1)) else { continue };
        let at = y(r + 1);
        if new.div_euclid(step) == old.div_euclid(step) || at > body.bottom() - 7.0 || at < top + 7.0 {
            continue;
        }
        if labels.last().is_some_and(|l| at - l.0 < 60.0) {
            continue;
        }
        let mark = new.div_euclid(step) * step;
        let clock = theme::clock(mark);
        let label = if mark % 60 == 0 { clock.get(..5) } else { clock.get(5..) };
        labels.push((at, label.unwrap_or_default().to_owned()));
    }

    let events = marks::events(hist, plan, view);
    Cache { key, under, shapes, over, labels, events, max, filled: end, textures: [heat_tex, wait_tex] }
}

/// Band `i` of the three bands of the Wait column, one pixel apart.
fn band(x: f32, w: f32, i: usize, ppp: f32) -> Rangef {
    let edge = |i: usize| ((x + w * i as f32 / 3.0) * ppp).round() / ppp;
    Rangef::new(edge(i), edge(i + 1) - if i < 2 { 1.0 / ppp } else { 0.0 })
}

enum Hit {
    Core(usize),
    Track(Track),
}

/// The tooltip of one point: the text lines, then (if any) the table of the heaviest processes.
#[derive(Default)]
struct Tip {
    lines: Vec<(String, Color32)>,
    top: Option<Vec<Row>>, // when not None it is not empty
}

struct Row {
    name: String,
    value: String,
    here: bool, // its main thread last ran on the hovered core
}

/// The leading processes of `s` by the hovered point's measure: by %CPU for a core, by the track's own measure
/// for a track.
fn top_rows(s: &Snapshot, hit: &Hit) -> Vec<Row> {
    // A core only lists processes from 1% of one core up. No process causes the Wait track (PSI is machine-wide only).
    type Pick = fn(&Proc) -> Option<f64>;
    type Show = fn(&Proc) -> String;
    let (n, pick, value): (usize, Pick, Show) = match *hit {
        Hit::Core(_) => (5, |p| Some(f64::from(p.cpu)).filter(|&v| v >= 1.0), |p| format!("{:.0}%", p.cpu)),
        Hit::Track(Track::Mem) => (3, |p| Some(p.mem as f64).filter(|&v| v > 0.0), |p| theme::bytes(p.mem)),
        Hit::Track(Track::Disk) => {
            (3, |p| p.io_ok.then(|| f64::from(p.io_r + p.io_w)).filter(|&v| v > 0.0), |p| theme::rate(p.io_r + p.io_w))
        }
        Hit::Track(Track::Net) => (
            3,
            |p| p.net_ok.then(|| f64::from(p.net_rx + p.net_tx)).filter(|&v| v > 0.0),
            |p| theme::rate(p.net_rx + p.net_tx),
        ),
        Hit::Track(Track::Gpu) => (3, |p| Some(f64::from(p.gpu)).filter(|&v| v > 0.0), |p| format!("{:.0}%", p.gpu)),
        Hit::Track(Track::Wait) => return Vec::new(),
    };
    let mut v: Vec<(&Proc, f64)> =
        s.procs.iter().filter_map(|p| pick(p).filter(|x| x.is_finite()).map(|x| (p, x))).collect();
    // ponytail: sorts the whole list every hovered frame; live has about 1,300 processes so it is still fast. If it
    // gets slow, use select_nth_unstable_by.
    // Ties are ordered by pid, so every draw comes out in the same order.
    v.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.key.pid.cmp(&b.0.key.pid)));
    v.truncate(n);
    v.into_iter()
        .map(|(p, _)| Row {
            name: p.name.chars().take(24).collect(),
            value: value(p),
            here: matches!(*hit, Hit::Core(c) if usize::from(p.last_cpu) == c),
        })
        .collect()
}

/// The tooltip lines for a point in the strata or the surface strip. `group`: the snapshots that the cell merges.
fn tip<'a>(hit: &Hit, group: impl Iterator<Item = &'a Snapshot>, per: u64) -> Tip {
    // Cells and lines both take the max of the group, so the tooltip must take that same tick.
    let score = |s: &Snapshot| match *hit {
        Hit::Core(c) => s.sys.cpu.cores.get(c).map_or(0.0, |k| k.busy),
        Hit::Track(Track::Mem) => mem_pct(s),
        Hit::Track(Track::Disk) => disk(s).0 + disk(s).1,
        Hit::Track(Track::Net) => net(s).0 + net(s).1,
        Hit::Track(Track::Gpu) => gpu(s).unwrap_or(-1.0),
        Hit::Track(Track::Wait) => wait(s).into_iter().fold(0.0, f32::max),
    };
    let (mut best, mut hot, mut gap) = (None::<&Snapshot>, false, false);
    for s in group {
        gap |= s.gap;
        if let Hit::Core(c) = hit {
            hot |= s.sys.cpu.cores.get(*c).is_some_and(|k| k.throttled);
        }
        if best.is_none_or(|b| score(s) >= score(b)) {
            best = Some(s);
        }
    }
    let Some(s) = best else { return Tip::default() };
    let time = theme::clock(s.wall);
    if gap {
        return Tip {
            lines: vec![(trf("{time}, gap: the machine was asleep or stalled", &[("time", &time)]), primary())],
            top: None,
        };
    }
    let mut lines = Vec::new();
    match *hit {
        Hit::Core(c) => {
            let Some(k) = s.sys.cpu.cores.get(c) else { return Tip::default() };
            let kind = match k.kind {
                CoreKind::P => " (P)",
                CoreKind::E => " (E)",
                CoreKind::Plain => "",
            };
            let (core, busy) = (format!("{c}{kind}"), pct0(k.busy));
            let mut line = trf("{time}, core {core}, {busy}", &[("time", &time), ("core", &core), ("busy", &busy)]);
            if k.mhz > 0 {
                line += &format!(", {} GHz", theme::num(f64::from(k.mhz) / 1000.0, 1));
            }
            if let Some(t) = k.temp {
                line += &format!(", {t}°C");
            }
            lines.push((line, primary()));
            if hot {
                lines.push((tr("This core is throttling from heat").into(), danger()));
            }
        }
        Hit::Track(t) => {
            let m = &s.sys.mem;
            let line = match t {
                Track::Mem => trf(
                    "RAM {pct} ({used} / {total}), swap {swap}",
                    &[
                        ("pct", &pct0(mem_pct(s))),
                        ("used", &theme::bytes(m.total.saturating_sub(m.avail))),
                        ("total", &theme::bytes(m.total)),
                        ("swap", &theme::bytes(m.swap_used)),
                    ],
                ),
                Track::Disk => {
                    let (r, w) = disk(s);
                    trf("Disk read {r}, write {w}", &[("r", &theme::rate(r)), ("w", &theme::rate(w))])
                }
                Track::Net => {
                    let (rx, tx) = net(s);
                    trf("Network receive {rx}, send {tx}", &[("rx", &theme::rate(rx)), ("tx", &theme::rate(tx))])
                }
                Track::Gpu if s.sys.gpus.is_empty() => tr("No GPU found").into(),
                Track::Gpu => {
                    let load = |g: &Gpu| if g.asleep { tr(NO_LOAD).into() } else { pct0(g.util) };
                    s.sys.gpus.iter().map(|g| format!("{} {}", g.name, load(g))).collect::<Vec<_>>().join(", ")
                }
                Track::Wait if !s.sys.psi.ok => tr("This machine does not expose PSI").into(),
                Track::Wait => {
                    let w = wait(s);
                    let w = [pct0(w[0]), pct0(w[1]), pct0(w[2])];
                    trf(
                        "Time spent waiting: CPU {cpu}, RAM {ram}, disk {disk}",
                        &[("cpu", &w[0]), ("ram", &w[1]), ("disk", &w[2])],
                    )
                }
            };
            lines.push((format!("{time}, {line}"), primary()));
        }
    }
    if per > 1 {
        lines.push((trf("Highest of {n} samples", &[("n", &per)]), muted()));
    }
    let mut out = Tip { lines, top: None };
    if !matches!(*hit, Hit::Track(Track::Wait)) {
        if s.procs.is_empty() {
            out.lines.push((tr("No processes were kept for this moment.").into(), muted()));
        } else {
            let rows = top_rows(s, hit);
            out.top = (!rows.is_empty()).then_some(rows);
        }
    }
    out
}

impl Strata {
    /// The window was just covered: when it shows again, draw the newest state, no finishing or catching up on
    /// animations.
    pub fn hidden(&mut self) {
        (self.seen, self.beat, self.reveal) = (None, None, None);
    }

    /// Returns the resource when the user clicks the number at the head of a column: "what is eating my RAM".
    pub fn show(&mut self, ui: &mut egui::Ui, hist: &History, sel: &mut Sel) -> Option<Res> {
        let (_, rect) = ui.allocate_space(ui.available_size());
        let (Some(live), Some(oldest)) = (hist.live(), hist.len().checked_sub(1).and_then(|i| hist.get(i))) else {
            let p = ui.painter_at(rect);
            text(&p, rect.center(), Align2::CENTER_CENTER, tr("Sampling."), Face::Text, 13.0, muted());
            return None;
        };
        let ppp = ui.ctx().pixels_per_point();
        let kinds: Vec<CoreKind> = live.sys.cpu.cores.iter().map(|c| c.kind).collect();
        let plan = Plan::new(rect, &kinds, ppp);
        let body = Rect::from_min_max(pos2(plan.rect.left(), plan.body_top()), pos2(plan.right, rect.bottom()));
        let surface = Rect::from_min_max(pos2(plan.rect.left(), plan.surface_top()), pos2(plan.right, body.top()));

        let id = ui.scope_id().with("strata");
        let resp = ui.interact(body, id, Sense::click_and_drag());
        resp.widget_info(|| WidgetInfo::labeled(Role::Canvas, true, tr("Timeline")));
        let surf = ui.interact(surface, id.with("surface"), Sense::hover());
        surf.widget_info(|| WidgetInfo::labeled(Role::Canvas, true, tr("Load per core")));

        sel.prune(hist);
        // The cursor just went away, by key, button or falling out of the ring buffer: this is live, show the present.
        if sel.cursor.is_none() && self.last_cursor.is_some() {
            self.follow();
        }
        let seqs = (oldest.seq, live.seq);
        let room = body.height() * ppp;
        let full = |zoom: usize| (room as u64 / u64::from(ZOOMS[zoom].0)).max(1);
        if !self.chosen && self.top.is_none() {
            self.zoom = auto_zoom(live.seq - oldest.seq + 1, room);
        }
        let mut view = self.view(seqs);
        // The cursor was changed from outside (key, event click), or the window got lower, and it is off screen: scroll
        // to it. If the user scrolled away from the cursor, leave it alone.
        if let Some(q) = sel.cursor
            && view.row_of(q).map_or(sel.cursor != self.last_cursor, |r| {
                r >= full(self.zoom) && (sel.cursor != self.last_cursor || r < self.last_rows)
            })
        {
            let g = q / view.per + full(self.zoom) / 2;
            self.scroll_to(g, view);
            view = self.view(seqs);
        }

        if ui.rect_contains_pointer(body) {
            let (scroll, zoom, pointer) =
                ui.input(|i| (i.smooth_scroll_delta().y, i.zoom_delta(), i.pointer.hover_pos()));
            ui.input_mut(|i| i.smooth_scroll_delta = Vec2::ZERO);
            self.zoom_acc += zoom.ln();
            // One wheel notch is ln = 0.2, which egui spreads over a few frames.
            if self.zoom_acc.abs() >= 0.15 {
                let next = if self.zoom_acc > 0.0 { self.zoom.saturating_sub(1) } else { self.zoom + 1 };
                self.zoom_acc -= 0.2f32.copysign(self.zoom_acc);
                let anchor = pointer.map_or(0.0, |p| (p.y - body.top()).max(0.0));
                self.zoom_to(next, anchor, seqs, ppp);
                view = self.view(seqs);
            }
            self.scroll_acc += scroll * ppp / view.px as f32;
            let rows = self.scroll_acc.trunc();
            if rows != 0.0 {
                self.scroll_acc -= rows;
                // Wheel down (negative delta) goes into the past. No scrolling beyond the oldest row.
                let floor = (view.oldest / view.per + full(self.zoom) - 1).min(view.g0);
                let g = view.g0.saturating_add_signed(rows as i64).max(floor);
                self.scroll_to(g, view);
                view = self.view(seqs);
            }
        }

        if resp.is_pointer_button_down_on()
            && let Some(p) = resp.interact_pointer_pos()
        {
            // Dragging off screen stops at the last visible row and does not pick a hidden place.
            let dy = (p.y - body.top()).min(body.height() - plan.px());
            let seq = view.seq_of_row(view.row_at(dy, ppp));
            // Dragging past the bottom of the data stops at the oldest snapshot; a click on empty space does nothing.
            let seq = seq.or_else(|| resp.dragged().then_some(view.oldest));
            if let Some(q) = seq.filter(|&q| hist.at_seq(q).is_some())
                && sel.cursor != Some(q)
            {
                sel.cursor = Some(q);
                // Other panels may have been drawn before this frame.
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(1));
            }
        }

        // With a cursor, pin the view so the layer being read does not drift away.
        if sel.cursor.is_some() && self.top.is_none() {
            self.top = Some(live.seq);
        }
        self.last_cursor = sel.cursor;
        self.range_control(ui, &plan, body.height(), seqs);
        self.last_rows = full(self.zoom);
        let view = self.view(seqs);

        let key = Key {
            newest: live.seq,
            g0: view.g0,
            zoom: self.zoom,
            rect: plan.rect,
            ppp,
            lang: lang().code,
            dark: theme::dark(),
        };
        let cache = match self.cache.take() {
            Some(c) if c.key == key => c,
            old => {
                #[cfg(test)]
                {
                    self.builds += 1;
                }
                build(ui.ctx(), hist, &plan, view, key, old)
            }
        };

        let shown = sel.cursor.and_then(|q| hist.at_seq(q)).unwrap_or(live);

        // The settling beat only runs when viewing the present, at the top, focused, and not right after a gap.
        let prev = live.seq.checked_sub(1).and_then(|q| hist.at_seq(q));
        let still = self.motion
            && sel.cursor.is_none()
            && self.top.is_none()
            && ui.input(|i| i.focused)
            && !live.gap
            && prev.is_none_or(|s| !s.gap);
        let (beat, shown_part) = self.tick(ui, live.seq, still);
        let pulse = beat.zip(prev).map(|(t, old)| pulse::Pulse { t, old });
        let row_h = view.px as f32 / ppp;
        let settled = pulse.as_ref().map_or(1.0, |b| pulse::settle(b.t));
        let dy = slide(prev.map(|s| s.seq), live.seq, view.per, (settled - 1.0) * row_h * ppp) / ppp;

        let p = ui.painter_at(rect);
        let picked = header(ui, &p, &plan, shown, cache.max);
        ground(&p, &plan, shown, cache.max, pulse.as_ref());
        // On app start the strata body is revealed from the ground down; column heads and surface strip show at once.
        let whole = p.clone();
        let edge = shown_part.map(|k| body.top() + k * body.height());
        let p = match edge {
            Some(y) => whole.with_clip_rect(Rect::from_min_max(rect.min, pos2(rect.right(), y))),
            None => p,
        };
        p.extend(cache.under.iter().cloned());
        if dy == 0.0 {
            p.extend(cache.shapes.iter().cloned());
        } else {
            let moving = p.with_clip_rect(Rect::from_min_max(pos2(rect.left(), body.top()), rect.max));
            moving.extend(cache.shapes.iter().cloned().map(|mut s| {
                s.translate(vec2(0.0, dy));
                s
            }));
            // The new layer peeks out just below the ground, fading in.
            let new = body.top()..=body.top() + row_h + dy;
            for x in plan.cols() {
                p.rect_filled(Rect::from_x_y_ranges(x, new.clone()), 0.0, panel().gamma_multiply(1.0 - settled));
            }
        }
        p.extend(cache.over.iter().cloned());
        if let Some(y) = edge {
            // Drill bit: the edge being revealed is a primary line.
            for x in plan.cols() {
                whole.rect_filled(Rect::from_x_y_ranges(x, y - 2.0..=y), 0.0, primary());
            }
        }
        if let Some(b) = &pulse {
            pulse::draw(&p, b.t, &plan, &live.sys.cpu.cores);
        }
        let empty = Rangef::new(cache.filled, body.bottom());
        if empty.span() >= 40.0 && shown_part.is_none() {
            // Say clearly that the empty space is "not measured", not "equal to 0".
            let at = pos2(plan.cores().center(), empty.min + (empty.span() / 2.0).min(48.0));
            let since = trf("Recording since {time}", &[("time", &theme::clock(oldest.wall))]);
            let note = p.layout_job(theme::job(&since, Face::Text, 13.0, muted()));
            let area = Align2::CENTER_CENTER.anchor_size(at, note.size());
            // A backing so the gap between the two core groups does not cut through the text.
            p.rect_filled(area.expand2(vec2(8.0, 2.0)), 0.0, panel());
            p.galley(area.min, note, muted());
        }

        let cursor = sel
            .cursor
            .and_then(|q| view.row_of(q))
            .map(|row| body.top() + (row as f32 + 0.5) * view.px as f32 / ppp)
            .filter(|&y| y < body.bottom());
        // Mark tags are drawn after the cursor, so work out their place first and let the time labels avoid them.
        let ys: Vec<f32> = cache.labels.iter().map(|l| l.0 + dy).collect();
        let tags = marks::draw(&p, &plan, view, sel, cursor, &ys, dy);
        let tick = marks::tick_x(&plan);
        for (y, (_, label)) in ys.iter().zip(&cache.labels) {
            // The cursor's time tag takes the whole time column, and a narrow one cannot hold a tag and a time:
            // labels yield.
            let hit = |t: &f32| (t - y).abs() < 13.0;
            if cursor.as_ref().is_some_and(hit) || !plan.wide && tags.iter().any(hit) {
                continue;
            }
            p.hline(tick..=tick + 3.0, *y, Stroke::new(plan.px(), muted()));
            let g = p.layout_job(theme::job(label, Face::Num, 11.0, muted()));
            let area = Align2::RIGHT_CENTER.anchor_size(pos2(tick - 3.0, *y), g.size());
            // A backing: in a narrow column the line joining marks A and B runs across the first digit.
            p.rect_filled(area, 0.0, canvas());
            p.galley(area.min, g, muted());
        }
        if sel.cursor.is_none() {
            let now = whole.layout_job(theme::job(tr("now"), Face::Strong, 11.0, primary()));
            // Text longer than the time column spills to the right instead of being cut at the window edge.
            let left = (tick - 3.0 - now.size().x).max(plan.rect.left() + 1.0);
            whole.galley(pos2(left, body.top() - 2.0 - now.size().y), now, primary());
        }
        marks::show_events(ui, &p, &plan, hist, &cache.events, sel, dy);
        if let Some(y) = cursor {
            let time = theme::clock(shown.wall);
            // A narrow time column has no room for seconds; the clock on the verdict strip still shows them.
            cursor_line(&p, &plan, y, if plan.wide { &time } else { time.get(..5).unwrap_or(&time) });
        }

        // Tooltip. `Tooltip` keeps itself inside the window.
        let (tip, from) = if let Some(at) = resp.hover_pos() {
            // Horizontal guide line: joins the same instant across all columns.
            let y = (at.y * ppp).round() / ppp;
            let left = plan.cores().min;
            p.rect_filled(Rect::from_min_max(pos2(left, y), pos2(plan.right, y + plan.px())), 0.0, primary());
            let row = view.row_at(at.y - body.top(), ppp);
            let hit = plan.hit(at.x);
            (hit.map_or_else(Tip::default, |h| tip(&h, view.group(hist, row), view.per)), &resp)
        } else if let Some(at) = surf.hover_pos() {
            let hit = plan.hit(at.x);
            (hit.map_or_else(Tip::default, |h| tip(&h, std::iter::once(shown), 1)), &surf)
        } else {
            (Tip::default(), &resp)
        };
        if !tip.lines.is_empty() {
            // A window narrower than 420 gets a narrower box too, so it does not spill past the edge.
            let width = (ui.ctx().content_rect().width() - 16.0).min(420.0);
            Tooltip::for_widget(from).at_pointer().gap(14.0).width(width).show(|ui| {
                for (line, color) in tip.lines {
                    ui.add(egui::Label::new(theme::rich(line, Face::Text, 13.0, color)).extend());
                }
                let Some(rows) = tip.top else { return };
                ui.label(theme::rich(tr("Heaviest on the whole machine then"), Face::Text, 11.0, muted()));
                // No `Grid`: it lays out with the previous frame's column widths, so on the first frame after
                // hovering to a column with longer names, the names overlap the numbers.
                let rows: Vec<_> = rows
                    .iter()
                    .map(|r| {
                        let (face, color) = if r.here { (Face::Strong, accent()) } else { (Face::Text, primary()) };
                        let name = galley(ui, &r.name, face, 13.0, color, f32::INFINITY);
                        (name, galley(ui, &r.value, Face::Num, 13.0, primary(), f32::INFINITY), r.here)
                    })
                    .collect();
                let names = rows.iter().map(|r| r.0.size().x).fold(0.0, f32::max);
                let values = rows.iter().map(|r| r.1.size().x).fold(0.0, f32::max);
                ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                for (name, value, here) in rows {
                    ui.horizontal(|ui| {
                        let pad = names - name.size().x + 12.0 + values - value.size().x;
                        ui.label(name);
                        ui.add_space(pad);
                        ui.label(value);
                        if here {
                            ui.add_space(12.0);
                            ui.label(theme::rich(tr("main thread on this core"), Face::Text, 11.0, muted()));
                        }
                    });
                }
            });
        }
        self.cache = Some(cache);
        picked
    }

    /// Changes the zoom level. When viewing the past, the moment `anchor` below the ground stays put.
    fn zoom_to(&mut self, next: usize, anchor: f32, seqs: (u64, u64), ppp: f32) {
        let next = next.min(ZOOMS.len() - 1);
        self.chosen = true;
        if next == self.zoom {
            return;
        }
        let view = self.view(seqs);
        self.zoom = next;
        if self.top.is_some() {
            let seq = view.seq_of_row(view.row_at(anchor, ppp)).unwrap_or(view.oldest);
            let after = self.view(seqs);
            self.scroll_to(seq / after.per + after.row_at(anchor, ppp), after);
        }
    }

    /// At the head of the time column: the time span in view and two zoom buttons.
    fn range_control(&mut self, ui: &mut egui::Ui, plan: &Plan, height: f32, seqs: (u64, u64)) {
        let (mid, y) = (marks::tick_x(plan) / 2.0 + plan.rect.left() / 2.0, plan.rect.top());
        let (px, per) = ZOOMS[self.zoom];
        let secs = height * plan.ppp / px as f32 * per as f32;
        let buttons = [
            (mid - 11.0, false, self.zoom + 1 < ZOOMS.len(), tr("Show a longer time")),
            (mid + 11.0, true, self.zoom > 0, tr("Show a shorter time")),
        ];
        let mut next = None;
        for (x, closer, on, label) in buttons {
            let rect = Rect::from_center_size(pos2(x, y + 36.0), Vec2::splat(18.0));
            ui.painter().rect_filled(rect, theme::ROUND, panel());
            let sense = if on { Sense::click() } else { Sense::hover() };
            let res = ui.interact(rect, ui.scope_id().with(label), sense);
            res.widget_info(|| WidgetInfo::labeled(Role::Button, on, label));
            let ink = if !on {
                rule()
            } else if res.hovered() || res.has_focus() {
                accent()
            } else {
                primary()
            };
            let (c, s) = (rect.center(), Stroke::new(1.5, ink));
            ui.painter().hline(c.x - 4.0..=c.x + 4.0, c.y, s);
            if closer {
                ui.painter().vline(c.x, c.y - 4.0..=c.y + 4.0, s);
            }
            if res.has_focus() {
                ui.painter().rect_stroke(rect, theme::ROUND, Stroke::new(1.5, accent()), egui::StrokeKind::Inside);
            }
            if res.on_hover_text(format!("{label}\n{}", tr("Ctrl and the wheel do the same."))).clicked() {
                next = Some(if closer { self.zoom.saturating_sub(1) } else { self.zoom + 1 });
            }
        }
        let p = ui.painter();
        // From one hour up, `dur` is too long for the time column.
        let min = secs as u64 / 60;
        let span = if min < 60 {
            theme::dur(secs.into())
        } else {
            trf("{h}h{m}", &[("h", &(min / 60)), ("m", &format_args!("{:02}", min % 60))])
        };
        let size = if plan.wide { 12.0 } else { 11.0 };
        text(p, pos2(mid, y + 14.0), Align2::CENTER_CENTER, &span, Face::Strong, size, primary());
        if let Some(next) = next {
            self.zoom_to(next, height / 2.0, seqs, plan.ppp);
        }
    }

    /// Records the live `seq` being drawn. Returns `t` (ms) of the running beat, and the revealed part of the strata
    /// if the opening animation is running. A beat only starts when `seq` grew by exactly 1 since the previous draw:
    /// after being hidden or switching tabs, draw the newest state directly, with no catching up.
    fn tick(&mut self, ui: &egui::Ui, seq: u64, still: bool) -> (Option<f32>, Option<f32>) {
        let now = ui.input(|i| i.time);
        if !self.opened {
            self.opened = true;
            self.reveal = still.then_some(now);
        }
        if self.seen != Some(seq) {
            self.beat = (self.seen.and_then(|q| q.checked_add(1)) == Some(seq)).then_some(now);
            self.seen = Some(seq);
        }
        // Clock of an animation `dur` ms long: while running, schedule the next frame; once it is over or its
        // conditions no longer hold, drop it.
        let run = |start: &mut Option<f64>, dur: f32| {
            let t = start.filter(|_| still).map(|at| ((now - at) * 1000.0) as f32);
            // Half a millisecond of slack so clock error does not produce one more frame.
            let t = t.filter(|&t| t < dur - 0.5);
            match t {
                Some(t) => {
                    let wait = f64::from(dur - t).min(33.0);
                    ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(wait / 1000.0));
                }
                None => *start = None,
            }
            t
        };
        let beat = run(&mut self.beat, pulse::BEAT_MS);
        (beat, run(&mut self.reveal, pulse::REVEAL_MS).map(pulse::revealed))
    }

    #[cfg(test)]
    pub fn scrolled(&self) -> bool {
        self.top.is_some()
    }

    /// Follow the present again, wherever it had been scrolled to.
    pub fn follow(&mut self) {
        self.top = None;
    }

    fn view(&self, (oldest, newest): (u64, u64)) -> View {
        let (px, per) = ZOOMS[self.zoom];
        let g0 = (self.top.unwrap_or(newest).min(newest) / per).max(oldest / per);
        View { g0, per, px, newest, oldest }
    }

    /// Sets the top group; reaching the present follows it again.
    fn scroll_to(&mut self, g: u64, view: View) {
        self.top = (g < view.newest / view.per).then(|| g * view.per + view.per - 1);
    }
}

/// Offset (pixels, negative means still above the old place) of the strata during a beat. With several ticks per
/// row, the row only slides when this tick opens a new row.
fn slide(prev: Option<u64>, seq: u64, per: u64, behind: f32) -> f32 {
    if prev.is_some_and(|q| q / per != seq / per) { behind.round() } else { 0.0 }
}

/// Column heads: each block's name, the viewed value in large print, the scale at the bottom. Clicking a block
/// returns its resource.
fn header(ui: &egui::Ui, p: &Painter, plan: &Plan, s: &Snapshot, max: [f32; 2]) -> Option<Res> {
    let y = plan.rect.top();
    let c = &s.sys.cpu;
    let value = |v: String| if s.gap { "–".to_owned() } else { v };
    let mut picked = None;
    // One block's click area, the color stripe on top of it and its tooltip. `about` is what the tooltip says.
    let mut head = |x: Rangef, res: Option<Res>, name: &str, number: &str, about: &str| {
        let area = Rect::from_x_y_ranges(x, y + 4.0..=y + HEAD_H - 2.0);
        // Outside Linux the traffic of each app is unknown, so there is no list to open.
        let click = res.filter(|r| LINUX || *r != Res::Net);
        let sense = if click.is_some() { Sense::click() } else { Sense::hover() };
        let hit = ui.interact(area, ui.scope_id().with(("head", name)), sense);
        hit.widget_info(|| {
            let role = if click.is_some() { Role::Button } else { Role::Label };
            WidgetInfo::labeled(role, true, format!("{name} {number}, {about}"))
        });
        if click.is_some() && (hit.hovered() || hit.has_focus()) {
            p.rect_filled(area, 0.0, panel());
        }
        p.rect_filled(area.with_max_y(area.top() + 3.0), 0.0, res.map_or_else(muted, hue));
        let mut hint = vec![format!("{name} {number}"), about.to_owned()];
        hint.retain(|l| !l.trim().is_empty());
        if let Some(r) = click {
            hint.push(trf("Click to list the apps that use the most: {name}", &[("name", &name)]));
            if matches!(r, Res::Disk | Res::Net) {
                hint.push(tr("The width is a square root, so small traffic still shows.").to_owned());
            }
        }
        if hit.on_hover_text(hint.join("\n")).clicked() {
            picked = res;
        }
    };

    let cores = plan.cores();
    if cores.span() > 0.0 {
        let total = value(pct0(c.total));
        let temp = c.pkg_temp.filter(|t| t.is_finite() && !s.gap).map(|t| format!("{t:.0}°C")).unwrap_or_default();
        head(cores, Some(Res::Cpu), tr("CPU"), &total, &temp);
        let name = text(p, pos2(cores.min, y + 10.0), Align2::LEFT_TOP, tr("CPU"), Face::Strong, 13.0, primary());
        let number = text(p, pos2(cores.min, y + 37.0), Align2::LEFT_CENTER, &total, Face::Display, 24.0, primary());
        text(p, pos2(number.right() + 8.0, y + 38.0), Align2::LEFT_CENTER, &temp, Face::Text, 12.0, muted());
        // The cell color scale, at the top right of the core block.
        let w = (cores.span() * 0.3).min(96.0);
        let (x1, mid) = (cores.max, name.center().y);
        let end = text(p, pos2(x1, mid), Align2::RIGHT_CENTER, "100%", Face::Text, 11.0, muted());
        let x0 = end.left() - 4.0 - w;
        // The mesh is colored by vertex: seamless at any ppp, interpolating exactly like `ramp` between nine stops.
        let mut mesh = Mesh::default();
        for i in 0..9u32 {
            let t = i as f32 / 8.0;
            mesh.colored_vertex(pos2(x0 + t * w, mid - 4.0), theme::ramp(t));
            mesh.colored_vertex(pos2(x0 + t * w, mid + 4.0), theme::ramp(t));
        }
        for v in (0..16).step_by(2) {
            mesh.add_triangle(v, v + 1, v + 2);
            mesh.add_triangle(v + 1, v + 3, v + 2);
        }
        p.add(mesh);
        text(p, pos2(x0 - 4.0, mid), Align2::RIGHT_CENTER, "0", Face::Text, 11.0, muted());
    }
    for (i, g) in plan.groups.iter().enumerate() {
        let part = c.cores.get(g.first..).unwrap_or_default();
        let part = &part[..part.len().min(g.n)];
        let avg = part.iter().map(|c| c.busy).sum::<f32>() / part.len().max(1) as f32;
        let kind = match g.kind {
            CoreKind::P => tr("P"),
            CoreKind::E => tr("E"),
            CoreKind::Plain => tr("Cores"),
        };
        // A group with few cores is narrow: drop the average first, then the core range. Measured with "100%" so
        // the text does not flicker with load.
        let room = plan.groups.get(i + 1).map_or(cores.max, |next| next.x - 4.0) - g.x;
        let width = |s: &str, face| p.layout_job(theme::job(s, face, 11.0, primary())).size().x;
        let mut label = format!("{kind} {}–{}", g.first, (g.first + g.n).saturating_sub(1));
        if width(&label, Face::Text) > room {
            label = kind.to_owned();
        }
        let r = text(p, pos2(g.x, y + 56.0), Align2::LEFT_CENTER, &label, Face::Text, 11.0, muted());
        // With one group this number repeats the large one above.
        if plan.groups.len() > 1 && r.width() + 6.0 + width("100%", Face::Strong) <= room {
            let avg = value(pct0(avg));
            text(p, pos2(r.right() + 6.0, y + 56.0), Align2::LEFT_CENTER, &avg, Face::Strong, 11.0, primary());
        }
    }

    for &(track, x, w) in &plan.tracks {
        let m = &s.sys.mem;
        // A short number to print, and a full sentence for the tooltip.
        let (number, about) = match track {
            Track::Mem => {
                let (used, total) = (theme::bytes(m.total.saturating_sub(m.avail)), theme::bytes(m.total));
                (pct0(mem_pct(s)), trf("{used} of {total}", &[("used", &used), ("total", &total)]))
            }
            Track::Gpu if s.sys.gpus.is_empty() => ("–".into(), tr("No GPU found").into()),
            Track::Gpu => match gpu(s) {
                Some(v) => {
                    let busiest = s.sys.gpus.iter().filter(|g| !g.asleep).max_by(|a, b| a.util.total_cmp(&b.util));
                    (pct0(v), busiest.map_or_else(String::new, |g| g.name.to_string()))
                }
                None => ("–".into(), tr(NO_LOAD).into()),
            },
            Track::Disk => {
                let (r, w) = disk(s);
                (short(r + w), trf("read {r}, write {w}", &[("r", &short(r)), ("w", &short(w))]))
            }
            Track::Net => {
                let (r, t) = net(s);
                (short(r + t), trf("in {r}, out {t}", &[("r", &short(r)), ("t", &short(t))]))
            }
            Track::Wait if !s.sys.psi.ok => ("–".into(), tr("not measured").into()),
            Track::Wait => {
                let [cpu, ram, disk] = wait(s).map(pct0);
                let args: [(&str, &dyn std::fmt::Display); 3] = [("cpu", &cpu), ("ram", &ram), ("disk", &disk)];
                (pct0(wait(s).into_iter().fold(0.0, f32::max)), trf("CPU {cpu}, RAM {ram}, disk {disk}", &args))
            }
        };
        let (number, about) = (value(number), if s.gap { String::new() } else { about });
        head(Rangef::new(x, x + w), track.res(), tr(track.full_name()), &number, &about);
        // Narrow column: text wider than the column is shrunk so it does not spill into the next one.
        let fit = |at: Pos2, s: &str, face, size: f32, ink| {
            let wide = p.layout_job(theme::job(s, face, size, ink)).size().x;
            let size = if wide > w { (size * w / wide).floor().max(8.0) } else { size };
            text(p, at, Align2::LEFT_CENTER, s, face, size, ink);
        };
        fit(pos2(x, y + 18.0), tr(track.name()), Face::Strong, 13.0, primary());
        fit(pos2(x, y + 37.0), &number, Face::Display, if plan.wide { 19.0 } else { 16.0 }, primary());
        match track {
            Track::Disk | Track::Net => {
                let v = max[usize::from(track == Track::Net)];
                let scale = format!("≤{}", short(v).replace(&format!("{}0", lang().dec), ""));
                fit(pos2(x, y + 56.0), &scale, Face::Text, 11.0, muted());
            }
            Track::Wait => {
                for (i, c) in [tr("C"), tr("R"), tr("D")].into_iter().enumerate() {
                    let at = pos2(band(x, w, i, plan.ppp).center(), y + 56.0);
                    text(p, at, Align2::CENTER_CENTER, c, Face::Text, 11.0, muted());
                }
            }
            _ => {}
        }
    }
    picked
}

/// Surface strip: the values at the viewed moment as columns growing from the ground.
fn ground(p: &Painter, plan: &Plan, s: &Snapshot, max: [f32; 2], beat: Option<&pulse::Pulse>) {
    let base = plan.body_top() - 2.0 * plan.px();
    let snap = |v: f32| (v * plan.ppp).round() / plan.ppp;
    // As the wave crest passes, the column cap hops off the body. After the wave it is a 2 px primary cap on top.
    let bar = |x: f32, w: f32, v: f32, fill: Color32, hop: f32| {
        let top = snap(base - unit(v) * BAR_H);
        p.rect_filled(Rect::from_min_max(pos2(x, top), pos2(x + w, base)), 0.0, fill);
        let up = snap(top - pulse::HOP * hop);
        p.rect_filled(Rect::from_min_max(pos2(x, snap(up - 2.0)), pos2(x + w, up)), 0.0, primary());
    };
    let n = s.sys.cpu.cores.len();
    // The value being drawn for column `i`: during a wave it goes from `old` to `new`.
    let at = |i: usize, old: Option<f32>, new: f32| match beat {
        Some(b) => b.bar(i, n, old.unwrap_or(new), new),
        None => (new, 0.0),
    };
    if s.gap {
        let mut shapes = Vec::new();
        for x in plan.cols() {
            hatch(Rect::from_x_y_ranges(x, base - BAR_H..=base), &mut shapes);
        }
        p.extend(shapes);
        return;
    }
    for g in &plan.groups {
        for i in 0..g.n {
            let Some(c) = s.sys.cpu.cores.get(g.first + i) else { break };
            let x = g.x + i as f32 * plan.pitch;
            let old = beat.and_then(|b| b.old.sys.cpu.cores.get(g.first + i)).map(|c| c.busy);
            let (busy, hop) = at(g.first + i, old, c.busy);
            let pour = beat.map_or(0.0, |b| b.pour(g.first + i, n, c.busy));
            let fill = theme::ramp(busy / 100.0);
            bar(x, plan.cell, busy / 100.0, mix(fill, canvas(), 0.4 * pour), hop);
            if c.throttled {
                let top = snap(base - unit(busy / 100.0) * BAR_H);
                p.rect_filled(
                    Rect::from_min_max(pos2(x, snap(top - 5.0)), pos2(x + plan.cell, snap(top - 3.0))),
                    0.0,
                    caution(),
                );
            }
        }
    }
    // The wave moves on through the resource columns, after the last core.
    for (k, &(track, x, w)) in plan.tracks.iter().enumerate() {
        let read = |s: &Snapshot| -> Option<Vec<f32>> {
            Some(match track {
                Track::Mem => vec![mem_pct(s) / 100.0],
                Track::Gpu if s.sys.gpus.is_empty() => return None,
                // When every card is asleep draw no column: a cap on the ground reads as 0%.
                Track::Gpu => vec![gpu(s)? / 100.0],
                Track::Disk => vec![burst(disk(s).0 / max[0]), burst(disk(s).1 / max[0])],
                Track::Net => vec![burst(net(s).0 / max[1]), burst(net(s).1 / max[1])],
                Track::Wait if !s.sys.psi.ok => return None,
                Track::Wait => wait(s).map(|v| v / 100.0).to_vec(),
            })
        };
        let Some(new) = read(s) else { continue };
        let old = beat.and_then(|b| read(b.old));
        let count = new.len() as f32;
        for (i, v) in new.into_iter().enumerate() {
            let (v, hop) = at(n + k, old.as_ref().and_then(|o| o.get(i).copied()), v);
            let from = snap(x + w * i as f32 / count);
            let to = snap(x + w * (i + 1) as f32 / count) - if i as f32 + 1.0 < count { plan.px() } else { 0.0 };
            bar(from, to - from, v, mix(canvas(), track.ink(), 0.6), hop);
        }
    }
}

/// Cross section: 2 px danger with a 1 px canvas border on each side, with the time.
fn cursor_line(p: &Painter, plan: &Plan, y: f32, time: &str) {
    let px = plan.px();
    let y = (y * plan.ppp).round() / plan.ppp;
    let line = Rect::from_min_max(pos2(plan.rect.left(), y - 2.0 * px), pos2(plan.right, y + 2.0 * px));
    p.rect_filled(line, 0.0, canvas());
    p.rect_filled(line.shrink2(vec2(0.0, px)), 0.0, danger());
    let galley = p.layout_job(theme::job(time, Face::NumStrong, 11.0, canvas()));
    // 1 point of padding on each side so the tag fits in the 56 time column, leaving 1 pixel for the canvas border.
    let min = pos2(plan.rect.left() + px, y - galley.size().y / 2.0 - 1.0);
    let tag = Rect::from_min_size(min, galley.size() + vec2(2.0, 2.0));
    p.rect_filled(tag.expand(px), 2.0, canvas());
    p.rect_filled(tag, 2.0, danger());
    p.galley(tag.min + vec2(1.0, 1.0), galley, canvas());
}

#[cfg(test)]
mod tests;
