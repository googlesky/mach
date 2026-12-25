//! The window frame: verdict strip, history column on the left,
//! tab row, tab content. Contract: docs/PLAN.md section 3.2, 7.4.

use crate::apps;
use crate::compare::Compare;
use crate::history::{History, Shared};
use crate::i18n::{self, LANGS, key, lang, tr, trf};
use crate::model::{LINUX, Level, Snapshot, Str};
use crate::strata::{Sel, Strata};
use crate::tables::Tables;
use crate::theme::{self, Face, accent, canvas, caution, danger, muted, primary, rule};
use eframe::egui::{self, Align2, Color32, Galley, Key, Pos2, Rect, Stroke, Ui, pos2, vec2};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

const STRIP_H: f32 = 64.0;
const TABS_H: f32 = 44.0;
const FILTER_MIN: f32 = 240.0;
const FILTER_MAX: f32 = 400.0;
const WIDE: f32 = 1280.0;
/// Narrower than this, the history column no longer stands beside the table and becomes a tab.
const NARROW: f32 = 900.0;
/// Shift with an arrow moves one minute (each tick is 1 second).
const PAGE: u64 = 60;
/// After this many seconds without new data the clock stops saying "Live".
const STALL_SECS: f64 = 5.0;

/// Shortcut sheet: (key, action). Key names are the same in every language.
const SHORTCUTS: [(&str, &str); 14] = [
    ("←  →", key("One sample older or newer")),
    ("Shift ←  →", key("One minute older or newer")),
    ("Home", key("Back to live")),
    ("A  B", key("Set mark A or B at the moment shown")),
    ("1  2  3  4", key("Apps, Processes, Machine, Compare")),
    ("/", key("Type in the filter")),
    ("↑  ↓  PgUp  PgDn", key("Move through the rows")),
    ("Enter", key("Open or close the chosen app")),
    ("Delete", key("End the chosen app or process")),
    ("T", key("Tree view in Processes")),
    ("Esc", key("Close details, clear the filter, then go live")),
    ("M", key("Turn motion on or off")),
    ("D", key("Dark or light colors")),
    ("?", key("Show or hide this list")),
];

/// Measurements over one second, for `MACH_STAT=1`.
#[derive(Default)]
struct Stat {
    frames: u32,
    focused: bool,
    // Frames requested by the compositor (configure, mouse, focus) do not record a cause here.
    causes: BTreeMap<String, u32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Tab {
    /// Only exists when the window is narrower than `NARROW`; wider, the history column is always on the left.
    History,
    #[default]
    Apps,
    Procs,
    Machine,
    Compare,
}

const TABS: [(Tab, &str); 5] = [
    (Tab::History, key("History")),
    (Tab::Apps, key("Apps")),
    (Tab::Procs, key("Processes")),
    (Tab::Machine, key("Machine")),
    (Tab::Compare, key("Compare")),
];

pub struct Mach {
    shared: Arc<Mutex<Shared>>,
    strata: Strata,
    sel: Sel,
    tab: Tab,
    tables: Tables,
    compare: Compare,
    /// The shortcut sheet is open.
    help: bool,
    stat: Option<Arc<Mutex<Stat>>>,
    /// Where the chosen language is remembered. `None` in tests, so the real configuration is never written.
    lang_file: Option<PathBuf>,
    /// Where motion on or off is remembered. `None` in tests, like `lang_file`.
    motion_file: Option<PathBuf>,
    /// Where the chosen palette is remembered. `None` in tests, like `lang_file`.
    theme_file: Option<PathBuf>,
    /// Nothing was chosen, so light or dark follows the system. Windows and macOS only, winit knows it there.
    follow: bool,
    /// The newest `seq` and when the interface first saw it.
    fresh: (u64, f64),
}

impl Mach {
    pub fn new(cc: &eframe::CreationContext<'_>, shared: Arc<Mutex<Shared>>, stat: bool) -> Self {
        let lang_file = i18n::file();
        let beside = |name| lang_file.as_ref().map(|p: &PathBuf| p.with_file_name(name));
        let (motion_file, theme_file) = (beside("motion"), beside("theme"));
        let read = |p: PathBuf| std::fs::read_to_string(p).ok();
        let look = theme_file.clone().and_then(read);
        theme::set_dark(dark_on(look.as_deref(), system_dark));
        theme::install(&cc.egui_ctx);
        let stat = stat.then(|| {
            if let Some(rs) = &cc.wgpu_render_state {
                let info = rs.adapter.get_info();
                eprintln!("adapter: {} ({:?})", info.name, info.backend);
            }
            let stat = Arc::<Mutex<Stat>>::default();
            let counter = stat.clone();
            // Print from a separate thread so measuring does not create frames of its own.
            std::thread::spawn(move || {
                let mut sec = 0u64;
                loop {
                    sec += 1;
                    std::thread::sleep(Duration::from_secs(1));
                    let s = std::mem::take(&mut *counter.lock().unwrap_or_else(PoisonError::into_inner));
                    let causes = format!("{:?}", s.causes);
                    eprintln!(
                        "{}",
                        trf(
                            "second {sec}: {n} frames, focus={focus}, {causes}",
                            &[("sec", &sec), ("n", &s.frames), ("focus", &s.focused), ("causes", &causes)],
                        )
                    );
                }
            });
            stat
        });
        let mut mach = Self { stat, lang_file, motion_file, theme_file, ..Self::from_shared(shared) };
        mach.follow = !LINUX && !matches!(look.as_deref().map(str::trim), Some("dark" | "light"));
        // `kdeglobals` sits at the root of the config directory, two levels above `mach/motion`.
        let kde = mach.motion_file.as_deref().and_then(|p| Some(p.parent()?.parent()?.join("kdeglobals")));
        let saved = mach.motion_file.clone().and_then(read);
        let kind = cc.wgpu_render_state.as_ref().map(|rs| rs.adapter.get_info().device_type);
        let no_gpu = kind == Some(eframe::wgpu::DeviceType::Cpu);
        mach.strata.motion = motion_on(saved.as_deref(), no_gpu, kde.and_then(read).as_deref());
        mach
    }

    fn from_shared(shared: Arc<Mutex<Shared>>) -> Self {
        Self {
            shared,
            strata: Strata::default(),
            sel: Sel::default(),
            tab: Tab::default(),
            tables: Tables::default(),
            compare: Compare::default(),
            help: false,
            stat: None,
            lang_file: None,
            motion_file: None,
            theme_file: None,
            follow: false,
            fresh: (0, 0.0),
        }
    }

    /// For kittest: history is already there, no collector thread.
    #[cfg(test)]
    pub fn with_history(hist: History) -> Self {
        Self::from_shared(Arc::new(Mutex::new(Shared { hist, ..Shared::default() })))
    }

    /// The whole interface, covering the window.
    pub fn draw(&mut self, ui: &mut Ui) {
        // Minimized or covered: do not paint, do not schedule a repaint. The collector thread keeps recording history.
        if hidden(ui.ctx()) {
            self.strata.hidden();
            return;
        }
        let system = ui.ctx().system_theme().map(|t| t == egui::Theme::Dark);
        if let Some(dark) = system.filter(|d| self.follow && *d != theme::dark()) {
            theme::set_dark(dark);
            theme::restyle(ui.ctx());
        }
        // Take the whole window, not the parent `ui`'s margins: layout breakpoints go by window width.
        let full = ui.ctx().content_rect();
        ui.set_clip_rect(full);
        ui.painter().rect_filled(full, 0.0, canvas());

        let shared = self.shared.clone();
        let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
        // Borrow the fields separately: `watch` is written through this same guard, no second lock.
        let Shared { hist, watch, detail } = &mut *guard;
        let hist: &History = hist;

        // If the collector thread dies or hangs, nobody asks for a repaint, so schedule a frame to be able to say so.
        let (now, seq) = (ui.input(|i| i.time), hist.live().map_or(0, |s| s.seq));
        if self.fresh.0 != seq {
            self.fresh = (seq, now);
        }
        ui.ctx().request_repaint_after(Duration::from_secs_f64(STALL_SECS + 1.0));

        self.keys(ui, hist);
        let narrow = full.width() < NARROW;
        if !narrow && self.tab == Tab::History {
            self.tab = Tab::Apps;
        }
        let left = match full.width() {
            w if w >= WIDE => (w * 0.4).clamp(620.0, 760.0).round(),
            w if w >= NARROW => 380.0,
            _ => 0.0,
        };
        let strip = Rect::from_min_size(full.min, vec2(full.width(), STRIP_H));
        let body = full.with_min_y(strip.bottom());
        let right = body.with_min_x(body.left() + left);
        let tabs = Rect::from_min_size(right.min, vec2(right.width(), TABS_H));
        // Tabs and the history column are painted first: a click
        // changes the verdict strip and content in this same frame.
        let tabs_end = self.tab_row(&mut child(ui, tabs), narrow);
        // The filter box sits on the right of the tab row; without enough room it moves to its own row.
        let mut top = tabs.bottom();
        if matches!(self.tab, Tab::Apps | Tab::Procs) {
            let room = right.right() - 12.0 - (tabs_end + 16.0);
            let rect = if room >= FILTER_MIN {
                let w = room.min(FILTER_MAX);
                Rect::from_min_size(pos2(right.right() - 12.0 - w, tabs.top() + 8.0), vec2(w, 28.0))
            } else {
                top += 36.0;
                Rect::from_min_size(pos2(right.left() + 12.0, tabs.bottom()), vec2(right.width() - 24.0, 28.0))
            };
            self.tables.filter_box(&mut child(ui, rect), rect);
        }
        self.back(ui);
        let content = right.with_min_y(top + 1.0);
        let column = if narrow { content } else { body.with_max_x(right.left() - 1.0) };
        if (!narrow || self.tab == Tab::History)
            && let Some(res) = self.strata.show(&mut child(ui, column), hist, &mut self.sel)
        {
            self.tables.sort_apps(res);
            self.tab = Tab::Apps;
        }

        // A cursor pushed out of the ring buffer returns to live, so no "Back to live" button hangs over live numbers.
        self.sel.prune(hist);
        let snap = self.sel.cursor.and_then(|q| hist.at_seq(q)).or(hist.live());

        if let Some(key) = self.verdict_strip(&mut child(ui, strip), snap, narrow)
            && let Some(s) = snap
        {
            self.tables.show_app(ui.ctx(), s, key);
            self.tab = Tab::Apps;
        }
        hline(ui, full.x_range(), strip.bottom());
        hline(ui, right.x_range(), top);
        if !narrow {
            vline(ui, right.left() - 1.0, body.y_range());
        }

        let mut pane = child(ui, content);
        match (self.tab, snap) {
            (Tab::History, _) => {}
            (Tab::Machine, Some(s)) => crate::machine::show(&mut pane, hist, s),
            (Tab::Machine | Tab::Procs | Tab::Apps, None) => note(&mut pane, tr("No data yet.")),
            (Tab::Apps, Some(s)) => {
                if self.tables.apps(&mut pane, hist, s, self.sel.cursor) {
                    self.tab = Tab::Procs;
                }
            }
            (Tab::Procs, Some(s)) => {
                let live = hist.live().unwrap_or(s);
                self.tables.procs(&mut pane, s, live, detail.as_ref(), self.sel.cursor);
            }
            (Tab::Compare, Some(s)) => {
                if let Some(key) = self.compare.show(&mut pane, hist, &mut self.sel) {
                    self.tables.show_app(pane.ctx(), s, key);
                    self.tab = Tab::Apps;
                }
            }
            (Tab::Compare, None) => note(&mut pane, tr("No data yet.")),
        }
        *watch = self.tables.selected.filter(|_| self.tab == Tab::Procs);
        self.key_sheet(ui.ctx());
    }

    fn keys(&mut self, ui: &Ui, hist: &History) {
        if ui.ctx().text_edit_focused() || self.tables.modal_open() || egui::Popup::is_any_open(ui.ctx()) {
            return;
        }
        let typed = |want: &str| ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Text(t) if t == want)));
        let ask = typed("?");
        if self.help {
            // The shortcut sheet is covering: only `?` and Esc work, no key falls through to the table below.
            let close = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape));
            self.help = !(close || ask);
            ui.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Key { .. } | egui::Event::Text(_))));
            return;
        }
        if ask {
            self.help = true;
            return;
        }
        if typed("/") {
            if !matches!(self.tab, Tab::Apps | Tab::Procs) {
                self.tab = Tab::Procs;
            }
            Tables::focus_filter(ui.ctx());
            return;
        }
        let rows = matches!(self.tab, Tab::Apps | Tab::Procs);
        // Vertical arrows always belong to the table: if it has no keyboard yet, give it, then the table reads the key.
        let vertical = [Key::ArrowUp, Key::ArrowDown, Key::PageUp, Key::PageDown];
        if rows && !Tables::has_focus(ui.ctx()) && ui.input(|i| vertical.iter().any(|&k| i.key_pressed(k))) {
            Tables::focus(ui.ctx(), self.tab == Tab::Apps);
        }
        // Horizontal arrows are always time, even while the table has the keyboard.
        let [older, newer] = ui.input_mut(|i| {
            [Key::ArrowLeft, Key::ArrowRight].map(|key| {
                let minutes = i.count_and_consume_key(egui::Modifiers::SHIFT, key) as u64;
                i.count_and_consume_key(egui::Modifiers::NONE, key) as u64 + PAGE * minutes
            })
        });
        self.step(hist, newer, older);
        // `key_pressed` counts repeats too: holding D would flash the whole window light and dark at the repeat rate.
        let once = |want: Key| {
            ui.input(|i| {
                i.events.iter().any(|e| {
                    matches!(e, egui::Event::Key { key, pressed: true, repeat: false, modifiers, .. }
                        if *key == want && modifiers.is_none())
                })
            })
        };
        if once(Key::Home) {
            self.go_live();
        }
        if rows
            && once(Key::Delete)
            && let Some(live) = hist.live()
        {
            self.tables.end_selected(ui.ctx(), live, self.tab == Tab::Apps);
        }
        if once(Key::M) {
            self.toggle_motion(ui.ctx());
        }
        if once(Key::D) {
            self.toggle_dark(ui.ctx());
        }
        ui.input(|i| {
            if self.tab == Tab::Procs && i.modifiers.is_none() && i.key_pressed(Key::T) {
                self.tables.toggle_tree();
            }
            let at = self.sel.cursor.or(hist.live().map(|s| s.seq));
            for (key, mark) in [(Key::A, &mut self.sel.a), (Key::B, &mut self.sel.b)] {
                if i.modifiers.is_none() && i.key_pressed(key) {
                    *mark = at;
                }
            }
            for (key, tab) in
                [(Key::Num1, Tab::Apps), (Key::Num2, Tab::Procs), (Key::Num3, Tab::Machine), (Key::Num4, Tab::Compare)]
            {
                if i.key_pressed(key) {
                    self.tab = tab;
                }
            }
        });
    }

    /// Esc steps back one stage at a time. Call after the filter box: egui drops a text input's focus at the start of
    /// the frame that has Esc, so only the filter box knows then that the key is its own, and it has swallowed it.
    fn back(&mut self, ui: &Ui) {
        if self.tables.modal_open()
            || egui::Popup::is_any_open(ui.ctx())
            || !ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape))
        {
            return;
        }
        let t = &mut self.tables;
        match self.tab {
            Tab::Apps if t.apps.selected.is_some() => t.apps.selected = None,
            Tab::Procs if t.selected.is_some() => t.selected = None,
            Tab::Apps | Tab::Procs if !t.filter.is_empty() => t.filter.clear(),
            _ => self.go_live(),
        }
        // The tab strip and the filter box are already painted.
        ui.ctx().request_repaint();
    }

    fn go_live(&mut self) {
        self.sel.cursor = None;
        self.strata.follow();
    }

    fn toggle_motion(&mut self, ctx: &egui::Context) {
        self.strata.motion = !self.strata.motion;
        if let Some(path) = &self.motion_file
            && let Err(e) = remember(path, if self.strata.motion { "on" } else { "off" })
        {
            eprintln!("{}", trf("mach: could not save the motion choice: {e}", &[("e", &e)]));
        }
        ctx.request_repaint();
    }

    fn toggle_dark(&mut self, ctx: &egui::Context) {
        self.follow = false;
        theme::set_dark(!theme::dark());
        theme::restyle(ctx);
        if let Some(path) = &self.theme_file
            && let Err(e) = remember(path, if theme::dark() { "dark" } else { "light" })
        {
            eprintln!("{}", trf("mach: could not save the color choice: {e}", &[("e", &e)]));
        }
        // Half of this frame was painted with the old palette: discard it and repaint within the frame.
        ctx.request_discard("dark");
    }

    /// Move the cursor `newer` ticks toward the new end or `older` ticks into the past. Reaching the newest goes live.
    fn step(&mut self, hist: &History, newer: u64, older: u64) {
        if newer == older {
            return;
        }
        let (Some(live), Some(oldest)) = (hist.live(), hist.len().checked_sub(1).and_then(|i| hist.get(i))) else {
            return;
        };
        let from = self.sel.cursor.unwrap_or(live.seq);
        let to = from.saturating_add(newer).saturating_sub(older).max(oldest.seq);
        self.sel.cursor = (to < live.seq).then_some(to);
    }

    /// The flat shortcut sheet, opened with `?`.
    fn key_sheet(&mut self, ctx: &egui::Context) {
        if !self.help {
            return;
        }
        let frame = egui::Frame::new().fill(canvas()).stroke(Stroke::new(1.0, primary())).inner_margin(20);
        let modal = egui::Modal::new(egui::Id::unique("mach-keys")).frame(frame).backdrop_color(theme::veil()).show(
            ctx,
            |ui| {
                ui.label(theme::rich(tr("Keyboard shortcuts"), Face::Strong, 15.0, primary()));
                ui.add_space(12.0);
                egui::Grid::new("keys").spacing([24.0, 6.0]).show(ui, |ui| {
                    for (keys, what) in SHORTCUTS {
                        ui.label(theme::rich(keys, Face::NumStrong, 13.0, accent()));
                        ui.label(theme::rich(tr(what), Face::Text, 13.0, primary()));
                        ui.end_row();
                    }
                });
            },
        );
        if modal.should_close() {
            self.help = false;
            ctx.request_repaint();
        }
    }

    /// Returns the right edge of the last tab.
    fn tab_row(&mut self, ui: &mut Ui, narrow: bool) -> f32 {
        let row = ui.max_rect();
        let mut x = row.left() + 4.0;
        for (tab, id) in TABS {
            if tab == Tab::History && !narrow {
                continue;
            }
            let name = tr(id);
            // Width is measured with bold text so tabs do not shift when selected.
            let width = galley(ui, name, Face::Strong, 15.0, primary(), f32::INFINITY).size().x + 24.0;
            let rect = Rect::from_min_size(pos2(x, row.top()), vec2(width, row.height()));
            let res = ui.interact(rect, ui.scope_id().with(id), egui::Sense::click());
            if res.clicked() {
                self.tab = tab;
            }
            let hint = match tab {
                Tab::History => "",
                Tab::Apps => "1",
                Tab::Procs => "2",
                Tab::Machine => "3",
                Tab::Compare => "4",
            };
            let res = if hint.is_empty() {
                res
            } else {
                res.on_hover_text(trf("Key {key}. Press ? to see all shortcuts.", &[("key", &hint)]))
            };
            let on = self.tab == tab;
            res.widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, true, on, name));
            let face = if on { Face::Strong } else { Face::Text };
            let color = if on || res.hovered() { primary() } else { muted() };
            let text = galley(ui, name, face, 15.0, color, f32::INFINITY);
            ui.painter().galley(Align2::CENTER_CENTER.anchor_size(rect.center(), text.size()).min, text, color);
            if on {
                let mark = Rect::from_min_max(pos2(rect.left() + 8.0, rect.bottom() - 3.0), rect.max - vec2(8.0, 0.0));
                ui.painter().rect_filled(mark, 0.0, accent());
            }
            x = rect.right();
        }
        x
    }

    /// Returns the app key when the user clicks the verdict to go to that app.
    fn verdict_strip(&mut self, ui: &mut Ui, snap: Option<&Snapshot>, narrow: bool) -> Option<Str> {
        let strip = ui.max_rect();
        let verdict = snap.map(|s| &s.verdict);
        // With no verdict yet, treat it as starting up (Note level); do not report "Running fine." before we know.
        let (level, line, detail) = match verdict {
            Some(v) if !v.line.is_empty() => {
                let parts: Vec<String> = v.detail.iter().map(ToString::to_string).collect();
                (v.level, v.line.to_string(), parts.join(" "))
            }
            _ => (Level::Note, tr("Sampling.").to_owned(), String::new()),
        };
        let (line, detail) = (line.as_str(), detail.as_str());
        let crit = level == Level::Crit;
        let (ink, soft) = if crit { (canvas(), canvas()) } else { (primary(), muted()) };
        if crit {
            ui.painter().rect_filled(strip, 0.0, danger());
        }
        if level == Level::Warn {
            ui.painter().rect_filled(Rect::from_min_size(strip.min, vec2(8.0, strip.height())), 0.0, caution());
        }
        let mid = strip.center().y;

        let brand = galley(ui, tr("mach"), Face::Display, 28.0, ink, f32::INFINITY);
        let brand = put(ui, pos2(strip.left() + 20.0, mid), Align2::LEFT_CENTER, brand);
        shape(ui.painter(), pos2(brand.right() + 22.0, mid), level, ink, 1.0);

        // The clock block on the right.
        let right = strip.right() - 16.0;
        let clock = snap.map_or_else(|| "--:--:--".into(), |s| theme::clock(s.wall));
        let clock = galley(ui, &clock, Face::Num, 20.0, ink, f32::INFINITY);
        let clock = put(ui, pos2(right, strip.top() + 24.0), Align2::RIGHT_CENTER, clock);
        let at = self.lang_button(ui, pos2(clock.left() - 10.0, strip.top() + 24.0), ink);
        let at = self.dark_button(ui, pos2(at - 6.0, strip.top() + 24.0), ink);
        let mut block_left = self.help_button(ui, pos2(at - 6.0, strip.top() + 24.0), ink);
        if self.sel.cursor.is_some() {
            let text = tr("Back to live");
            // 104 is enough for Vietnamese; a longer phrase makes the button wider.
            let width = (galley(ui, text, Face::Text, 13.0, primary(), f32::INFINITY).size().x + 16.0).max(104.0);
            // The strip's colors inverted, so while viewing the past the way back is obvious.
            let paper = if crit { danger() } else { canvas() };
            let button = egui::Button::new(theme::rich(text, Face::Strong, 13.0, paper)).fill(ink);
            let area = Rect::from_min_size(pos2(right - width, strip.top() + 38.0), vec2(width, 22.0));
            block_left = block_left.min(area.left());
            let res = ui
                .put(area, button)
                .on_hover_text(trf("Key {key}. Press ? to see all shortcuts.", &[("key", &"Home")]));
            if res.clicked() {
                self.go_live();
            }
        } else {
            let stalled = ui.input(|i| i.time) - self.fresh.1 > STALL_SECS;
            let (text, face, color) =
                if stalled { (tr("No new data"), Face::Strong, ink) } else { (tr("Live"), Face::Text, soft) };
            let live = galley(ui, text, face, 13.0, color, f32::INFINITY);
            put(ui, pos2(right, strip.top() + 52.0), Align2::RIGHT_CENTER, live);
        }

        let x = brand.right() + 42.0;
        let room = (block_left - 16.0 - x).max(40.0);
        // One large line; if it does not fit, size 20; if it still does not fit, wrap.
        let mut head = galley(ui, line, Face::Display, if narrow { 20.0 } else { 28.0 }, ink, f32::INFINITY);
        if head.size().x > room {
            let mut job = theme::job(line, Face::Display, 20.0, ink);
            job.wrap.max_width = room;
            job.wrap.max_rows = 2;
            head = ui.painter().layout_job(job);
        }
        let sub = (!detail.is_empty()).then(|| galley(ui, detail, Face::Text, 13.0, soft, room));
        let height = head.size().y + sub.as_ref().map_or(0.0, |g| g.size().y);
        let top = (mid - height / 2.0).max(strip.top());
        let head = put(ui, pos2(x, top), Align2::LEFT_TOP, head);
        if let Some(sub) = sub {
            put(ui, pos2(x, head.bottom()), Align2::LEFT_TOP, sub);
        }

        // Clickable when the verdict points at an app in the snapshot being viewed. The click area stops
        // before the clock block, and is added after the text so the text does not hide the mouse.
        let snap = snap?;
        let focus = snap.verdict.focus.as_ref()?;
        let app = snap.apps.iter().find(|a| a.key == *focus)?;
        let area = Rect::from_min_max(strip.min, pos2(block_left - 8.0, strip.bottom()));
        let hint = trf("Show {name} in Apps", &[("name", &apps::display_name(&app.key, &app.name))]);
        let res = ui.interact(area, ui.scope_id().with("verdict"), egui::Sense::click());
        res.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &hint));
        res.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(&hint).clicked().then(|| app.key.clone())
    }
}

/// Button frame on the verdict strip, right middle at `at`. Painted only in the strip's text color, so it reads at all
/// four levels, including on the danger background.
fn strip_button(ui: &Ui, id: &str, at: Pos2, width: f32, label: &str, ink: Color32) -> egui::Response {
    let rect = Align2::RIGHT_CENTER.anchor_size(at, vec2(width, 22.0));
    let res = ui.interact(rect, ui.scope_id().with(id), egui::Sense::click());
    res.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    let edge = if res.hovered() { 2.0 } else { 1.0 };
    ui.painter().rect_stroke(rect, theme::ROUND, Stroke::new(edge, ink), egui::StrokeKind::Inside);
    if res.has_focus() {
        // Outer ring, in the strip's text color so it shows even on the danger background.
        ui.painter().rect_stroke(rect.expand(3.0), theme::ROUND + 3.0, Stroke::new(2.0, ink), egui::StrokeKind::Inside);
    }
    res
}

impl Mach {
    /// The button that opens the shortcut sheet. Returns its left edge.
    fn help_button(&mut self, ui: &mut Ui, at: Pos2, ink: Color32) -> f32 {
        let label = tr("Keyboard shortcuts");
        let res = strip_button(ui, "help", at, 22.0, label, ink);
        let rect = res.rect;
        let text = galley(ui, "?", Face::Strong, 13.0, ink, f32::INFINITY);
        ui.painter().galley(Align2::CENTER_CENTER.anchor_size(rect.center(), text.size()).min, text, ink);
        if res.on_hover_text(label).clicked() {
            self.help = true;
        }
        rect.left()
    }

    /// The light/dark button, a half-filled circle. Returns its left edge.
    fn dark_button(&mut self, ui: &mut Ui, at: Pos2, ink: Color32) -> f32 {
        let label = if theme::dark() { tr("Switch to light colors") } else { tr("Switch to dark colors") };
        let res = strip_button(ui, "dark", at, 22.0, label, ink);
        let left = res.rect.left();
        let (c, r) = (res.rect.center(), 5.5);
        let half = (0..=16).map(|i| c + r * egui::Vec2::angled((i as f32 / 16.0 - 0.5) * std::f32::consts::PI));
        ui.painter().add(egui::Shape::convex_polygon(half.collect(), ink, Stroke::NONE));
        ui.painter().circle_stroke(c, r, Stroke::new(1.5, ink));
        let hint = trf("Key {key}. Press ? to see all shortcuts.", &[("key", &"D")]);
        if res.on_hover_text(format!("{label}\n{hint}")).clicked() {
            self.toggle_dark(ui.ctx());
        }
        left
    }

    /// The button with the current language code, right middle at `at`; clicking opens the list. Returns its left edge.
    fn lang_button(&mut self, ui: &mut Ui, at: Pos2, ink: Color32) -> f32 {
        let code = lang().code.to_uppercase();
        let text = galley(ui, &code, Face::Strong, 12.0, ink, f32::INFINITY);
        let res = strip_button(ui, "lang", at, text.size().x + 12.0, &code, ink);
        let rect = res.rect;
        ui.painter().galley(Align2::CENTER_CENTER.anchor_size(rect.center(), text.size()).min, text, ink);

        let was_open = egui::Popup::is_id_open(ui.ctx(), egui::Popup::default_response_id(&res));
        let frame = egui::Frame::new().fill(canvas()).stroke(Stroke::new(1.0, primary())).inner_margin(4);
        egui::Popup::menu(&res).frame(frame).show(|ui| {
            for l in &LANGS {
                let on = l.code == lang().code;
                let name = theme::rich(l.name, Face::Text, 13.0, if on { canvas() } else { primary() });
                if ui.add(egui::Button::new(name).selected(on)).clicked() {
                    self.choose(ui.ctx(), l.code);
                }
            }
        });
        // Esc that closes the list stops there, it does not also deselect the table row.
        if was_open {
            ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape));
        }
        rect.left()
    }

    fn choose(&mut self, ctx: &egui::Context, code: &str) {
        if !i18n::set(code) {
            return;
        }
        if let Some(path) = &self.lang_file
            && let Err(e) = i18n::save(path)
        {
            eprintln!("{}", trf("mach: could not save the language choice: {e}", &[("e", &e)]));
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(tr("mach").into()));
        // The tabs and history column were painted before this strip: repaint so everything is in one language.
        ctx.request_repaint();
    }
}

/// Status shape: never color alone (section 7.2). On the danger strip the diamond is printed in the canvas color.
/// `k`: size relative to the shape on the verdict strip.
pub fn shape(p: &egui::Painter, c: Pos2, level: Level, ink: Color32, k: f32) {
    let at = |x: f32, y: f32| c + vec2(x, y) * k;
    match level {
        Level::Ok => {
            p.circle_filled(c, 5.0 * k, accent());
        }
        Level::Note => {
            p.circle_stroke(c, 7.0 * k, Stroke::new(1.5, primary()));
        }
        Level::Warn => {
            let points = vec![at(0.0, -9.0), at(10.0, 8.0), at(-10.0, 8.0)];
            let edge = Stroke::new(if k < 1.0 { 1.0 } else { 1.5 }, primary());
            p.add(egui::Shape::convex_polygon(points, caution(), edge));
        }
        Level::Crit => {
            let points = vec![at(0.0, -10.0), at(10.0, 0.0), at(0.0, 10.0), at(-10.0, 0.0)];
            p.add(egui::Shape::convex_polygon(points, ink, Stroke::NONE));
        }
    }
}

/// A saved choice wins. With no choice, follow KDE: `AnimationDurationFactor=0` means the user wants reduced motion.
/// Without a GPU the CPU draws every frame, which takes it most of a second in a virtual machine.
fn motion_on(saved: Option<&str>, no_gpu: bool, kdeglobals: Option<&str>) -> bool {
    match saved.map(str::trim) {
        Some("on") => true,
        Some("off") => false,
        _ => !no_gpu && !kdeglobals.is_some_and(reduced_motion),
    }
}

fn reduced_motion(kdeglobals: &str) -> bool {
    let mut in_kde = false;
    kdeglobals.lines().map(str::trim).any(|line| {
        if line.starts_with('[') {
            in_kde = line == "[KDE]";
            return false;
        }
        in_kde
            && line.split_once('=').is_some_and(|(k, v)| {
                k.trim() == "AnimationDurationFactor" && v.trim().parse::<f32>().is_ok_and(|v| v == 0.0)
            })
    })
}

/// A saved choice wins. With no choice, follow the desktop.
fn dark_on(saved: Option<&str>, system: impl FnOnce() -> bool) -> bool {
    match saved.map(str::trim) {
        Some("dark") => true,
        Some("light") => false,
        _ => system(),
    }
}

/// Whether the desktop prefers a dark interface, asked through xdg-desktop-portal since winit does not know on Linux.
/// With no portal, or no answer after one second, assume light.
// ponytail: only asked at startup. To follow Plasma while running, listen for the `SettingChanged` signal.
fn system_dark() -> bool {
    if !LINUX {
        return false; // `draw` follows the system from the first frame on.
    }
    let (send, recv) = std::sync::mpsc::channel();
    // Own thread: busctl's `--timeout` does not cover connecting;
    // if the bus accepts and goes silent it waits 90 seconds.
    std::thread::spawn(move || {
        let out = std::process::Command::new("busctl")
            .args(["--user", "--timeout=1", "call", "org.freedesktop.portal.Desktop"])
            .args(["/org/freedesktop/portal/desktop", "org.freedesktop.portal.Settings", "Read", "ss"])
            .args(["org.freedesktop.appearance", "color-scheme"])
            .stderr(std::process::Stdio::null())
            .output();
        let _ = send.send(out.is_ok_and(|out| prefers_dark(&out.stdout)));
    });
    recv.recv_timeout(Duration::from_secs(1)).unwrap_or(false)
}

/// The portal's reply, shaped `v v u 1`: 1 prefers dark, 2 prefers light, 0 says nothing.
fn prefers_dark(reply: &[u8]) -> bool {
    reply.trim_ascii_end().ends_with(b"u 1")
}

fn remember(path: &Path, word: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(path.parent().unwrap_or(path))?;
    std::fs::write(path, format!("{word}\n"))
}

fn hidden(ctx: &egui::Context) -> bool {
    ctx.input(|i| i.viewport().visible()) == Some(false)
}

fn child(ui: &mut Ui, rect: Rect) -> Ui {
    let mut c = ui.new_child(egui::UiBuilder::new().max_rect(rect));
    c.set_clip_rect(rect.intersect(ui.clip_rect()));
    c
}

/// One line of text, cut with an ellipsis past `width`.
pub fn galley(ui: &Ui, s: &str, face: Face, size: f32, color: Color32, width: f32) -> Arc<Galley> {
    let mut job = theme::job(s, face, size, color);
    job.wrap.max_width = width;
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    ui.painter().layout_job(job)
}

/// Place text exactly at `pos` using anchor `align`. Uses a real Label to get an accessibility name.
pub fn put(ui: &mut Ui, pos: Pos2, align: Align2, text: Arc<Galley>) -> Rect {
    let rect = align.anchor_size(pos, text.size());
    ui.put(rect, egui::Label::new(text).selectable(false));
    rect
}

/// A rule line at least 1 physical px thick, snapped to the pixel grid so it does not blur at fractional scales.
pub fn hline(ui: &Ui, x: egui::Rangef, y: f32) {
    let ppp = ui.ctx().pixels_per_point();
    let top = (y * ppp).floor() / ppp;
    ui.painter().rect_filled(Rect::from_x_y_ranges(x, top..=top + ppp.round().max(1.0) / ppp), 0.0, rule());
}

pub fn vline(ui: &Ui, x: f32, y: egui::Rangef) {
    let ppp = ui.ctx().pixels_per_point();
    let left = (x * ppp).floor() / ppp;
    ui.painter().rect_filled(Rect::from_x_y_ranges(left..=left + ppp.round().max(1.0) / ppp, y), 0.0, rule());
}

fn note(ui: &mut Ui, text: &str) {
    let center = ui.max_rect().center();
    let text = galley(ui, text, Face::Text, 15.0, muted(), f32::INFINITY);
    put(ui, center, Align2::CENTER_CENTER, text);
}

impl eframe::App for Mach {
    /// eframe does not call `ui` while the window is hidden, only this function.
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        if hidden(ctx) {
            self.strata.hidden();
        }
    }

    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        if let Some(stat) = &self.stat {
            let causes = ui.ctx().repaint_causes();
            let mut s = stat.lock().unwrap_or_else(PoisonError::into_inner);
            s.frames += 1;
            s.focused = ui.input(|i| i.focused);
            for c in causes {
                let file = c.file.rsplit('/').next().unwrap_or(c.file);
                *s.causes.entry(format!("{file}:{}", c.line)).or_default() += 1;
            }
        }
        self.draw(ui);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::act::{Action, Sig};
    use crate::fake::fake;
    use crate::model::{AppKind, Detail, Guard, Proc};
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use std::cell::{Ref, RefCell, RefMut};
    use std::rc::Rc;

    fn app<'a>(mach: Mach, size: [f32; 2], ppp: f32) -> Harness<'a> {
        let mut mach = mach;
        let mut h = theme::testkit::harness(size, ppp).build_ui(move |ui| mach.draw(ui));
        h.run();
        h
    }

    fn snap(name: &str, mach: Mach, size: [f32; 2], ppp: f32) {
        app(mach, size, ppp).snapshot(name);
    }

    /// History whose live snapshot is the `fake(900)` snapshot `back` ticks before the newest.
    fn live_at(back: usize) -> History {
        let full = fake(900);
        let mut h = History::new();
        for i in (back..full.len()).rev() {
            h.push(full.get(i).unwrap().clone());
        }
        h
    }

    fn machine_tab(mut m: Mach) -> Mach {
        m.tab = Tab::Machine;
        m
    }

    fn rewound() -> Mach {
        let hist = fake(900);
        // 130 ticks before the live snapshot: in the middle of the thermal throttling stretch.
        let seq = hist.get(130).unwrap().seq;
        let mut m = Mach::with_history(hist);
        m.sel.cursor = Some(seq);
        m
    }

    #[test]
    fn snap_ui_machine_1440x900() {
        snap("snap_ui_machine_1440x900", machine_tab(Mach::with_history(fake(900))), [1440.0, 900.0], 1.0);
    }

    #[test]
    fn snap_ui_machine_1440x2560() {
        snap("snap_ui_machine_1440x2560", machine_tab(Mach::with_history(fake(900))), [1440.0, 2560.0], 0.75);
    }

    /// Narrow window: the history column takes the whole window, as the first tab.
    #[test]
    fn snap_ui_history_800x900() {
        let mut m = Mach::with_history(fake(900));
        m.tab = Tab::History;
        snap("snap_ui_history_800x900", m, [800.0, 900.0], 1.0);
    }

    #[test]
    fn tall_machine_tab_adds_per_device_traces() {
        let tall = app(machine_tab(Mach::with_history(fake(900))), [1440.0, 2560.0], 0.75);
        tall.get_by_label("History");
        // Disks and sensors appear twice: once in the number table, once in the traces.
        assert_eq!(tall.query_all_by_label("nvme1n1").count(), 2);
        assert_eq!(tall.query_all_by_label("Wi-Fi").count(), 2);
        let short = app(machine_tab(Mach::with_history(fake(900))), [1440.0, 900.0], 1.0);
        assert!(short.query_by_label("History").is_none());
    }

    #[test]
    fn snap_ui_machine_1100x800() {
        snap("snap_ui_machine_1100x800", machine_tab(Mach::with_history(fake(900))), [1100.0, 800.0], 0.84);
    }

    #[test]
    fn snap_ui_machine_800x900() {
        snap("snap_ui_machine_800x900", machine_tab(Mach::with_history(fake(900))), [800.0, 900.0], 1.0);
    }

    #[test]
    fn snap_ui_crit() {
        snap("snap_ui_crit", machine_tab(Mach::with_history(live_at(130))), [1440.0, 900.0], 1.0);
    }

    #[test]
    fn snap_ui_warn() {
        // A fairly narrow window: the long warning sentence must drop to size 20.
        snap("snap_ui_warn", machine_tab(Mach::with_history(fake(900))), [900.0, 600.0], 1.0);
    }

    #[test]
    fn snap_ui_rewound() {
        snap("snap_ui_rewound", machine_tab(rewound()), [1440.0, 900.0], 1.0);
    }

    #[test]
    fn snap_ui_empty() {
        let h = app(machine_tab(Mach::with_history(History::new())), [1440.0, 900.0], 1.0);
        h.get_by_label("Sampling.");
        h.get_by_label("--:--:--");
        let mut h = h;
        h.snapshot("snap_ui_empty");
    }

    #[test]
    fn snapshot_with_missing_data_does_not_panic() {
        // Exactly the state right after a real start: there are numbers but no verdict yet, PSI and sensors are empty.
        let mut s = Snapshot::default();
        s.sys.cpu.cores = vec![crate::model::Core::default(); 6];
        let mut hist = History::new();
        hist.push(s);
        let h = app(machine_tab(Mach::with_history(hist)), [1440.0, 900.0], 1.0);
        h.get_by_label("Sampling.");
        h.get_by_label("This machine does not expose PSI.");
        h.get_by_label("no swap");
        assert!(h.query_by_label("Power and battery").is_none());
    }

    #[test]
    fn tabs_by_click_and_number_keys() {
        let mut h = app(Mach::with_history(fake(900)), [1440.0, 900.0], 1.0);
        // Opening the app shows the Apps table.
        h.get_by_label("App table");
        h.get_by_label("Machine").click();
        h.run();
        h.get_by_label("Memory");
        h.get_by_label("Compare").click();
        h.run();
        h.get_by_label("not set");
        h.get_by_label("Apps").click();
        h.run();
        h.get_by_label("App table");
        h.key_press(Key::Num2);
        h.run();
        h.get_by_label("Process table");
        for (key, want) in [(Key::Num1, "App table"), (Key::Num4, "not set"), (Key::Num3, "Memory")] {
            h.key_press(key);
            h.run();
            h.get_by_label(want);
        }
    }

    #[test]
    fn home_key_and_back_to_live_button() {
        let live = theme::clock(fake(900).live().unwrap().wall);
        let past = theme::clock(fake(900).get(130).unwrap().wall);
        assert_ne!(live, past);
        for by_key in [true, false] {
            let mut h = app(machine_tab(rewound()), [1440.0, 900.0], 1.0);
            // The clock and package temperature are those of the cross-section, not of the live snapshot.
            h.get_by_label(&past);
            assert!(h.query_all_by_label("97°C").next().is_some());
            assert!(h.query_by_label("Live").is_none());
            if by_key {
                h.key_press(Key::Home);
            } else {
                h.get_by_label("Back to live").click();
            }
            h.run();
            h.get_by_label("Live");
            h.get_by_label(&live);
            assert!(h.query_all_by_label("97°C").next().is_none());
        }
    }

    #[test]
    fn cursor_pushed_out_of_the_buffer_returns_to_live() {
        let mut m = Mach::with_history(fake(900));
        m.sel.cursor = Some(1_000_000);
        app(m, [1440.0, 900.0], 1.0).get_by_label("Live");
    }

    // ---- Shortcuts ----

    fn press(h: &mut App, key: Key) -> Option<u64> {
        h.key_press(key);
        h.run();
        h.state().sel.cursor
    }

    /// Shift and an arrow: move one minute.
    fn minute(h: &mut App, key: Key) -> Option<u64> {
        h.key_press_modifiers(egui::Modifiers::SHIFT, key);
        h.run();
        h.state().sel.cursor
    }

    fn type_text(h: &mut App, text: &str) {
        h.event(egui::Event::Text(text.into()));
        h.run();
    }

    fn keys_app<'a>(mach: Mach) -> App<'a> {
        let mach = Rc::new(RefCell::new(mach));
        let inner = mach.clone();
        let mut h = theme::testkit::harness([1440.0, 900.0], 1.0).build_ui(move |ui| inner.borrow_mut().draw(ui));
        h.run();
        App { h, mach }
    }

    #[test]
    fn keys_move_the_cursor_and_set_marks() {
        // seq 1..=900, newest 900.
        let mut h = keys_app(Mach::with_history(fake(900)));
        assert_eq!(press(&mut h, Key::ArrowRight), None, "nothing is newer when live");
        press(&mut h, Key::A);
        assert_eq!(h.state().sel.a, Some(900), "when live the mark is at the newest tick");
        assert_eq!(press(&mut h, Key::ArrowLeft), Some(899));
        assert_eq!(press(&mut h, Key::ArrowLeft), Some(898));
        assert_eq!(press(&mut h, Key::ArrowRight), Some(899));
        assert_eq!(press(&mut h, Key::ArrowRight), None, "past the newest end is live");
        assert_eq!(minute(&mut h, Key::ArrowLeft), Some(840));
        assert_eq!(minute(&mut h, Key::ArrowLeft), Some(780));
        press(&mut h, Key::B);
        assert_eq!((h.state().sel.a, h.state().sel.b), (Some(900), Some(780)));
        assert_eq!(minute(&mut h, Key::ArrowRight), Some(840));
        assert_eq!(minute(&mut h, Key::ArrowRight), None);
        // Past the oldest end it stops there.
        for _ in 0..16 {
            minute(&mut h, Key::ArrowLeft);
        }
        assert_eq!(h.state().sel.cursor, Some(1));
        assert_eq!(press(&mut h, Key::Home), None);
        // Keys still work while hovering (tooltip showing).
        h.hover_at(pos2(200.0, 500.0));
        h.run_steps(8);
        assert_eq!(press(&mut h, Key::ArrowLeft), Some(899));
    }

    #[test]
    fn vertical_arrows_move_the_table_horizontal_ones_time() {
        for tab in [Tab::Apps, Tab::Procs] {
            let m = Mach::with_history(fake(900));
            // Fairly short so the table is longer than one page.
            let size = [1440.0, 640.0];
            let mut h = if tab == Tab::Apps { apps_app(m, size, 1.0) } else { procs_app(m, size, 1.0) };
            // Position of the selected row in the table.
            let at = |h: &App| {
                let t = &h.state().tables;
                match tab {
                    Tab::Apps => t.apps.shown().iter().position(|k| Some(k) == t.apps.selected.as_ref()),
                    _ => t.shown().iter().position(|&pid| t.selected.is_some_and(|k| k.pid == pid)),
                }
            };
            // Just opened, nothing clicked yet: the down key must already select the first row.
            assert_eq!((at(&h), press(&mut h, Key::ArrowDown), at(&h)), (None, None, Some(0)));
            assert!(Tables::has_focus(&h.ctx));
            press(&mut h, Key::ArrowDown);
            assert_eq!(at(&h), Some(1));
            // While the table has the keyboard, horizontal arrows are still time and the selected row stays put.
            assert_eq!(press(&mut h, Key::ArrowLeft), Some(899));
            assert_eq!(minute(&mut h, Key::ArrowLeft), Some(839));
            assert_eq!(press(&mut h, Key::ArrowRight), Some(840));
            press(&mut h, Key::Home);
            assert_eq!(at(&h), Some(1));
            assert_eq!(press(&mut h, Key::PageDown), None);
            let page = at(&h).unwrap() - 1;
            assert!(page >= 5, "a page is only {page} rows");
            press(&mut h, Key::PageUp);
            assert_eq!(at(&h), Some(1));
            for _ in 0..3 {
                press(&mut h, Key::PageUp);
            }
            assert_eq!(at(&h), Some(0), "past the top of the table it stops at the first row");
            // A tab without a table: vertical arrows do nothing, horizontal are still time.
            press(&mut h, Key::Num3);
            assert_eq!(press(&mut h, Key::ArrowDown), None);
            assert_eq!(press(&mut h, Key::ArrowLeft), Some(899));
        }
    }

    #[test]
    fn click_the_timeline_then_use_keys() {
        let mut h = procs_app(Mach::with_history(fake(900)), [1440.0, 900.0], 1.0);
        let p = proc_named(&live(&h), "rustc");
        h.get_by_label(&label(&p)).click();
        h.run();
        let at = pos2(200.0, 500.0);
        h.drag_at(at);
        h.drop_at(at);
        h.run();
        let seq = h.state().sel.cursor.expect("clicking the history column sets the cursor");
        assert_eq!(press(&mut h, Key::ArrowLeft), Some(seq - 1));
        assert_eq!(h.state().tables.selected, Some(p.key));
    }

    /// Click the number at the top of a column: go to the Apps table, sorted by that resource.
    #[test]
    fn clicking_a_column_total_sorts_the_apps() {
        let mut h = keys_app(machine_tab(Mach::with_history(fake(900))));
        h.query_all_by_label_contains("Memory 95%").next().unwrap().click();
        h.run();
        h.run();
        assert!(h.state().tab == Tab::Apps);
        let ram = |k: &Str| live(&h).apps.iter().find(|a| a.key == *k).unwrap().mem;
        let shown = h.state().tables.apps.shown();
        assert!(shown.len() > 5 && shown.windows(2).all(|w| ram(&w[0]) >= ram(&w[1])));
    }

    #[test]
    fn filter_dialog_and_language_list_capture_keys() {
        let blocked = |h: &mut App| {
            for key in [Key::ArrowDown, Key::PageDown, Key::ArrowLeft, Key::A, Key::B, Key::Num3] {
                press(h, key);
            }
            type_text(h, "?");
            let m = h.state();
            assert_eq!((m.sel.cursor, m.sel.a, m.sel.b, m.help), (None, None, None, false));
            assert!(m.tab == Tab::Procs);
        };
        let mut h = procs_app(processes_m(), [1440.0, 900.0], 1.0);
        h.key_press(Key::Slash);
        type_text(&mut h, "/");
        blocked(&mut h);
        h.key_press(Key::Escape);
        h.run();
        h.get_by_label("Kill").click();
        h.run();
        blocked(&mut h);
        h.key_press(Key::Escape);
        h.run();
        h.get_by_label("EN").click();
        h.run();
        blocked(&mut h);
        // Once everything is closed, keys work again.
        h.key_press(Key::Escape);
        h.run();
        press(&mut h, Key::Num3);
        assert!(h.state().tab == Tab::Machine);
    }

    #[test]
    fn open_language_list_keeps_arrows_from_the_table() {
        let mut h = procs_app(Mach::with_history(fake(900)), [1440.0, 900.0], 1.0);
        let p = proc_named(&live(&h), "rustc");
        h.get_by_label(&label(&p)).click();
        h.run();
        h.get_by_label("EN").click();
        h.run();
        press(&mut h, Key::ArrowDown);
        press(&mut h, Key::ArrowUp);
        press(&mut h, Key::ArrowUp);
        h.get_by_label("Tiếng Việt");
        assert_eq!(h.state().tables.selected, Some(p.key));
        assert_eq!(h.state().sel.cursor, None);
    }

    #[test]
    fn shortcut_sheet() {
        let mut m = Mach::with_history(fake(900));
        m.tables.apps.selected = Some("app:firefox".into());
        let mut h = keys_app(m);
        // The button on the verdict strip has the same name as the sheet, so the sheet is recognised by a line inside.
        let open = |h: &App| h.query_by_label("One sample older or newer").is_some();
        for close_with_esc in [true, false] {
            if close_with_esc {
                h.get_by_label("Keyboard shortcuts").click();
                h.run();
            } else {
                type_text(&mut h, "?");
            }
            assert!(open(&h));
            // While it is open no other key does anything.
            assert_eq!(press(&mut h, Key::ArrowLeft), None);
            press(&mut h, Key::Num3);
            assert!(h.state().tab == Tab::Apps);
            if close_with_esc {
                h.key_press(Key::Escape);
                h.run();
            } else {
                type_text(&mut h, "?");
            }
            assert!(!open(&h));
            assert!(h.state().tables.apps.selected.is_some(), "Esc closes the shortcut sheet, keeps the selection");
        }
        // Hovering a tab shows a tooltip with its key.
        let at = h.get_by_label("Compare").rect().center();
        h.hover_at(at);
        h.run_steps(8);
        h.get_by_label("Key 4. Press ? to see all shortcuts.");
    }

    #[test]
    fn snap_ui_shortcuts() {
        let mut h = keys_app(machine_tab(Mach::with_history(fake(900))));
        type_text(&mut h, "?");
        h.snapshot("snap_ui_shortcuts");
    }

    // ---- Compare tab ----

    fn compare_m(a: Option<u64>, b: Option<u64>) -> Mach {
        let mut m = Mach::with_history(fake(900));
        m.tab = Tab::Compare;
        (m.sel.a, m.sel.b) = (a, b);
        m
    }

    #[test]
    fn snap_ui_compare_1440x900() {
        // A: the thermal throttling stretch. B not set: the live snapshot, the low RAM stretch.
        snap("snap_ui_compare_1440x900", compare_m(Some(770), None), [1440.0, 900.0], 1.0);
    }

    #[test]
    fn snap_ui_compare_800x900() {
        snap("snap_ui_compare_800x900", compare_m(Some(770), Some(880)), [800.0, 900.0], 1.0);
    }

    /// A medium and short window, Vietnamese, rewound and with both marks.
    #[test]
    fn snap_ui_compare_900x600() {
        assert!(crate::i18n::set("vi"));
        let mut m = compare_m(Some(770), Some(880));
        m.sel.cursor = Some(820);
        snap("snap_ui_compare_900x600", m, [900.0, 600.0], 1.0);
    }

    #[test]
    fn snap_ui_compare_empty() {
        let h = app(compare_m(None, None), [1440.0, 900.0], 1.0);
        let mut h = h;
        h.get_by_label("not set");
        h.snapshot("snap_ui_compare_empty");
    }

    #[test]
    fn snap_vi_compare() {
        assert!(crate::i18n::set("vi"));
        snap("snap_vi_compare", compare_m(Some(770), None), [1440.0, 900.0], 1.0);
    }

    /// A is a trimmed history snapshot (over 32 apps), B is live. "late" only gets
    /// heavy after A, Firefox exits after A, postgres stops giving readable I/O.
    fn two_meanings_of_none() -> Mach {
        let mut m = compare_m(None, None);
        push_apps(&m, |apps| {
            for i in 0..30 {
                apps.push(crate::model::App { key: format!("zz{i:02}").into(), ..Default::default() });
            }
            apps.push(crate::model::App { key: "late".into(), name: "late".into(), ..Default::default() });
        });
        m.sel.a = Some(901);
        push_apps(&m, |apps| {
            apps.retain(|a| &*a.key != "app:firefox");
            for a in apps {
                match &*a.key {
                    "late" => a.cpu = 500.0,
                    "ctr:3f2a9c1b77d0" => a.io_cov = crate::model::Cov::None,
                    _ => {}
                }
            }
        });
        m
    }

    #[test]
    fn compare_none_has_two_meanings() {
        let h = keys_app(two_meanings_of_none());
        h.get_by_label("late, CPU/core: A outside top at A, B 500%, –");
        // Firefox exited: B is a full snapshot of all apps, so absent means 0 and the difference can be computed.
        let a = {
            let m = h.state();
            let shared = m.shared.lock().unwrap();
            app_named(shared.hist.at_seq(901).unwrap(), "app:firefox")
        };
        let mem = theme::bytes(a.mem + a.swap);
        h.get_by_label(&format!("Firefox, RAM: A {mem}, B not running, −{mem}"));
        // An app that exists but has unreadable numbers is not "not running".
        assert!(h.query_by_label_contains("postgres (podman 3f2a9c1b77d0), Disk: A").is_some());
        assert!(h.query_by_label_contains("B –, –").is_some());
    }

    #[test]
    fn compare_cpu_label_names_its_scale() {
        let h = app(compare_m(Some(770), None), [640.0, 900.0], 1.0);
        h.get_by_label_contains("CPU, all cores, CPU, all cores: A ");
        h.get_by_label_contains("cargo, CPU/core: A ");
    }

    #[test]
    fn compare_same_beat_and_b_older_than_a() {
        // A and B on the same tick: no app changed, the machine changed by 0.
        let h = keys_app(compare_m(Some(770), Some(770)));
        h.get_by_label("0 s apart");
        h.get_by_label("No app changed noticeably.");
        // B older than A: the direction is still A to B.
        let h = keys_app(compare_m(Some(880), Some(770)));
        h.get_by_label("1 min apart, B is earlier than A");
        let used = |seq| {
            let hist = fake(900);
            let m = &hist.at_seq(seq).unwrap().sys.mem;
            m.total - m.avail
        };
        let (a, b) = (used(880), used(770));
        assert!(a > b);
        let want = format!("RAM, RAM: A {}, B {}, −{}", theme::bytes(a), theme::bytes(b), theme::bytes(a - b));
        h.get_by_label(&want);
    }

    #[test]
    fn compare_buttons_set_swap_and_clear() {
        let mut h = keys_app(compare_m(None, None));
        let marks = |h: &App| (h.state().sel.a, h.state().sel.b);
        h.get_by_label("Set A here").click();
        h.run();
        assert_eq!(marks(&h), (Some(900), None), "when live the mark is at the newest tick");
        minute(&mut h, Key::ArrowLeft);
        h.get_by_label("Set B here").click();
        h.run();
        assert_eq!(marks(&h), (Some(900), Some(840)));
        h.get_by_label("Swap A and B").click();
        h.run();
        assert_eq!(marks(&h), (Some(840), Some(900)));
        h.get_by_label("Clear").click();
        h.run();
        assert_eq!(marks(&h), (None, None));
        // B is the live snapshot: swapping pins the newest tick into A.
        h.state_mut().sel.a = Some(770);
        h.run();
        h.get_by_label("Swap A and B").click();
        h.run();
        assert_eq!(marks(&h), (Some(900), Some(770)));
    }

    #[test]
    fn compare_recomputes_only_when_needed() {
        for (b, after_tick) in [(None, 2), (Some(880), 1)] {
            let mut h = keys_app(compare_m(Some(770), b));
            h.hover_at(pos2(1000.0, 500.0));
            h.run();
            press(&mut h, Key::ArrowLeft);
            assert_eq!(h.state().compare.builds, 1);
            push(&h, |_| {});
            h.run();
            assert_eq!(h.state().compare.builds, after_tick, "B = {b:?}");
        }
    }

    #[test]
    fn compare_clicking_a_row_opens_apps() {
        let mut m = compare_m(Some(770), None);
        // The filter box is hiding the target, so it must be cleared.
        m.tables.filter = "firefox".into();
        let mut h = keys_app(m);
        h.get_by_label_contains("Google Chrome, RAM: A").click();
        h.run();
        h.run();
        assert!(h.state().tab == Tab::Apps);
        assert_eq!(h.state().tables.apps.selected.as_deref(), Some(CHROME));
        assert_eq!(h.state().tables.filter, "");
        h.get_by_label("App Google Chrome");

        // Not in the tick being viewed: clicking goes nowhere.
        let mut h = keys_app(two_meanings_of_none());
        h.get_by_label_contains("Firefox, RAM: A").click();
        h.run();
        assert!(h.state().tab == Tab::Compare);
        assert_eq!(h.state().tables.apps.selected, None);
    }

    #[test]
    fn mark_out_of_the_buffer_is_cleared_in_compare() {
        let mut m = Mach::with_history(fake(3600));
        m.tab = Tab::Compare;
        (m.sel.a, m.sel.b) = (Some(1), Some(2));
        // A mark that falls out of the ring buffer must be cleared.
        let mach = Rc::new(RefCell::new(m));
        let inner = mach.clone();
        let mut h = theme::testkit::harness([800.0, 900.0], 1.0).build_ui(move |ui| inner.borrow_mut().draw(ui));
        h.run();
        let mut h = App { h, mach };
        push(&h, |_| {});
        h.run();
        assert_eq!((h.state().sel.a, h.state().sel.b), (None, Some(2)));
        h.get_by_label("not set");
    }

    // ---- Processes tab ----

    /// The theme's harness carries no state, so keep `Mach` behind an `Rc` for tests to still read inside.
    struct App<'a> {
        h: Harness<'a>,
        mach: Rc<RefCell<Mach>>,
    }

    impl<'a> std::ops::Deref for App<'a> {
        type Target = Harness<'a>;
        fn deref(&self) -> &Harness<'a> {
            &self.h
        }
    }

    impl std::ops::DerefMut for App<'_> {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.h
        }
    }

    impl App<'_> {
        fn state(&self) -> Ref<'_, Mach> {
            self.mach.borrow()
        }

        fn state_mut(&self) -> RefMut<'_, Mach> {
            self.mach.borrow_mut()
        }
    }

    fn procs_app<'a>(mut mach: Mach, size: [f32; 2], ppp: f32) -> App<'a> {
        mach.tab = Tab::Procs;
        // Fake function: returns exactly the action it got, touches no process.
        mach.tables.act = |a| Err(format!("fake {a:?}"));
        let mach = Rc::new(RefCell::new(mach));
        let inner = mach.clone();
        let mut h = theme::testkit::harness(size, ppp).build_ui(move |ui| inner.borrow_mut().draw(ui));
        h.run();
        App { h, mach }
    }

    fn live(h: &App) -> Snapshot {
        h.state().shared.lock().unwrap().hist.live().unwrap().clone()
    }

    fn proc_named(s: &Snapshot, name: &str) -> Proc {
        s.procs.iter().find(|p| &*p.name == name).unwrap().clone()
    }

    fn label(p: &Proc) -> String {
        format!("{} ({})", p.name, p.key.pid)
    }

    /// Push a new tick with an edited process list.
    fn push(h: &App, edit: impl FnOnce(&mut Vec<Proc>)) {
        let arc = h.state().shared.clone();
        let mut shared = arc.lock().unwrap();
        let mut s = shared.hist.live().unwrap().clone();
        s.seq += 1;
        let mut procs = s.procs.to_vec();
        edit(&mut procs);
        s.procs = procs.into();
        shared.hist.push(s);
    }

    /// Select a process by name, with the `Detail` as if the collector thread had finished reading it.
    fn select(mach: &mut Mach, name: &str) -> Proc {
        let mut shared = mach.shared.lock().unwrap();
        let s = shared.hist.live().unwrap();
        let p = proc_named(s, name);
        shared.detail = Some(Detail {
            key: p.key,
            exe: format!("/usr/lib/rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin/{name}"),
            cwd: "/home/lan/source code/mach".into(),
            cgroup: format!(
                "/user.slice/user-1000.slice/user@1000.service/app.slice/{}.service",
                p.app.replace(':', "-")
            ),
            fds: 1272,
            vm_swap: 300 << 20,
            pss: 560 << 20,
            read_total: 9 << 30,
            write_total: 0,
            started_wall: 1_798_000_000,
        });
        mach.tables.selected = Some(p.key);
        p
    }

    fn processes_m() -> Mach {
        let mut m = Mach::with_history(fake(900));
        select(&mut m, "rustc");
        m
    }

    #[test]
    fn snap_ui_processes_1440x900() {
        procs_app(processes_m(), [1440.0, 900.0], 1.0).snapshot("snap_ui_processes_1440x900");
    }

    #[test]
    fn snap_ui_processes_1100x800() {
        procs_app(processes_m(), [1100.0, 800.0], 0.84).snapshot("snap_ui_processes_1100x800");
    }

    #[test]
    fn snap_ui_processes_800x900() {
        procs_app(processes_m(), [800.0, 900.0], 1.0).snapshot("snap_ui_processes_800x900");
    }

    #[test]
    fn snap_ui_processes_tree() {
        let m = Mach::with_history(fake(900));
        // Build a three generation tree and a collapsed branch so the picture has every kind of connector line.
        {
            let mut shared = m.shared.lock().unwrap();
            let mut s = shared.hist.live().unwrap().clone();
            let mut procs = s.procs.to_vec();
            let (cargo, kate) = (proc_named(&s, "cargo").key.pid, proc_named(&s, "rustc").key.pid);
            for p in &mut procs {
                if &*p.name == "ld.lld" {
                    p.ppid = cargo;
                }
                assert_ne!(p.key.pid, 1);
                if &*p.name == "kate" {
                    p.ppid = kate;
                }
            }
            s.seq += 1;
            s.procs = procs.into();
            shared.hist.push(s);
        }
        let mut h = procs_app(m, [1440.0, 900.0], 1.0);
        h.key_press(Key::T);
        h.run();
        let chrome = proc_named(&live(&h), "chrome").key.pid;
        h.get_by_label(&format!("Collapse branch {chrome}")).click();
        h.run();
        h.get_by_label(&format!("Expand branch {chrome}"));
        assert!(!h.state().tables.shown().contains(&proc_named(&live(&h), "chrome_gpu").key.pid));
        h.snapshot("snap_ui_processes_tree");
    }

    #[test]
    fn snap_ui_processes_filter() {
        let mut m = Mach::with_history(fake(900));
        m.tables.filter = "user:lan cpu>abc ram>300M".into();
        procs_app(m, [1440.0, 900.0], 1.0).snapshot("snap_ui_processes_filter");
    }

    #[test]
    fn snap_ui_processes_rewound() {
        let mut m = rewound();
        select(&mut m, "rustc");
        let mut h = procs_app(m, [1440.0, 900.0], 1.0);
        let rest = {
            let arc = h.state().shared.clone();
            let shared = arc.lock().unwrap();
            let s = shared.hist.get(130).unwrap();
            format!(
                "Only the heaviest processes were kept for that moment ({}). Others: {}, {} CPU and {} in total.",
                s.procs.len(),
                s.rest.procs,
                theme::pct(s.rest.cpu),
                theme::bytes(s.rest.mem)
            )
        };
        h.get_by_label(&rest);
        h.snapshot("snap_ui_processes_rewound");
    }

    #[test]
    fn snap_ui_confirm() {
        let mut h = procs_app(processes_m(), [1440.0, 900.0], 1.0);
        h.get_by_label("Kill").click();
        h.run();
        h.snapshot("snap_ui_confirm");
    }

    #[test]
    fn snap_ui_confirm_session() {
        let mut m = Mach::with_history(fake(900));
        select(&mut m, "wireplumber");
        let mut h = procs_app(m, [1440.0, 900.0], 1.0);
        // Part of the desktop session, so even TERM must ask.
        h.get_by_label("Terminate").click();
        h.run();
        let p = proc_named(&live(&h), "wireplumber");
        h.get_by_label(&format!("Terminate {}?", label(&p)));
        h.get_by_label("Cancel").click();
        h.run();
        h.get_by_label("Kill").click();
        h.run();
        h.snapshot("snap_ui_confirm_session");
    }

    /// startplasma or a compositor started from a tty lives in `session-N.scope`: the guard is not Session but a TERM
    /// there loses the whole session.
    #[test]
    fn term_asks_for_a_login_session_process() {
        for guard in [Guard::NoPerm, Guard::Own] {
            let mut h = procs_app(processes_m(), [1440.0, 900.0], 1.0);
            let key = proc_named(&live(&h), "rustc").app;
            let arc = h.state().shared.clone();
            let mut shared = arc.lock().unwrap();
            let mut s = shared.hist.live().unwrap().clone();
            s.seq += 1;
            let mut apps = s.apps.to_vec();
            apps.iter_mut().filter(|a| a.key == key).for_each(|a| (a.kind, a.guard) = (AppKind::Session, guard));
            s.apps = apps.into();
            shared.hist.push(s);
            drop(shared);
            h.run();
            for what in ["Terminate", "Pause"] {
                h.get_by_label(what).click();
                h.run();
                h.get_by_label_contains("It is part of your desktop session.");
                h.get_by_label("Cancel").click();
                h.run();
            }
        }
    }

    #[test]
    fn lost_data_stops_saying_live() {
        let mut h = procs_app(processes_m(), [1440.0, 900.0], 1.0);
        h.get_by_label("Live");
        let dt = f64::from(h.input().predicted_dt);
        h.run_steps((STALL_SECS / dt) as usize + 40);
        h.get_by_label("No new data");
        push(&h, |_| {});
        h.run();
        h.get_by_label("Live");
    }

    #[test]
    fn term_asks_when_the_app_is_unknown() {
        let mut h = procs_app(processes_m(), [1440.0, 900.0], 1.0);
        let arc = h.state().shared.clone();
        let mut shared = arc.lock().unwrap();
        let mut s = shared.hist.live().unwrap().clone();
        s.seq += 1;
        s.apps = Vec::new().into();
        shared.hist.push(s);
        drop(shared);
        h.run();
        h.get_by_label("Terminate").click();
        h.run();
        assert!(h.state().tables.modal_open());
        h.get_by_label("Cancel");
    }

    fn by_key(h: &App, cmp: impl Fn(&Proc, &Proc) -> std::cmp::Ordering) -> Vec<i32> {
        let mut procs = live(h).procs.to_vec();
        procs.sort_by(|a, b| cmp(a, b).then(a.key.pid.cmp(&b.key.pid)));
        procs.iter().map(|p| p.key.pid).collect()
    }

    #[test]
    fn sort_and_reverse() {
        let mut h = procs_app(Mach::with_history(fake(900)), [1440.0, 900.0], 1.0);
        assert_eq!(h.state().tables.shown(), by_key(&h, |a, b| b.cpu.total_cmp(&a.cpu)));
        h.get_by_label("Sort by RAM").click();
        h.run();
        assert_eq!(h.state().tables.shown(), by_key(&h, |a, b| b.mem.cmp(&a.mem)));
        h.get_by_label("Sort by RAM").click();
        h.run();
        assert_eq!(h.state().tables.shown(), by_key(&h, |a, b| a.mem.cmp(&b.mem)));
    }

    #[test]
    fn filter_slash_and_esc() {
        let mut h = procs_app(rewound(), [1440.0, 900.0], 1.0);
        h.state_mut().tab = Tab::Machine;
        h.run();
        assert!(h.query_by_label("Filter").is_none());
        h.key_press(Key::Slash);
        h.event(egui::Event::Text("/".into()));
        h.run();
        assert!(h.state().tab == Tab::Procs && h.ctx.text_edit_focused());
        h.get_by_label("Filter");
        assert_eq!(h.state().tables.filter, "", "the / must not get into the box");
        h.event(egui::Event::Text("root".into()));
        h.key_press(Key::Num3);
        h.key_press(Key::Home);
        h.key_press(Key::T);
        h.run();
        assert!(h.state().tab == Tab::Procs, "number keys do not change tab while typing");
        assert!(h.state().sel.cursor.is_some(), "Home does not go live while typing");
        assert_eq!(h.state().tables.filter, "root");
        h.key_press(Key::Escape);
        h.run();
        assert_eq!(h.state().tables.filter, "");
        assert!(!h.ctx.text_edit_focused());
        h.key_press(Key::Num3);
        h.run();
        assert!(h.state().tab == Tab::Machine);
    }

    #[test]
    fn filter_leaves_only_matching_rows() {
        let mut h = procs_app(Mach::with_history(fake(900)), [1440.0, 900.0], 1.0);
        h.state_mut().tables.filter = "user:root".into();
        h.run();
        let s = live(&h);
        let mut shown = h.state().tables.shown();
        shown.sort_unstable();
        let want: Vec<i32> = s.procs.iter().filter(|p| &*p.user == "root").map(|p| p.key.pid).collect();
        assert!(!want.is_empty() && want.len() < s.procs.len());
        assert_eq!(shown, want);
        h.state_mut().tables.filter = "no-such-thing".into();
        h.run();
        h.get_by_label("No process matches.");
    }

    #[test]
    fn selection_follows_prockey_and_arrows() {
        let mut h = procs_app(Mach::with_history(fake(900)), [1440.0, 900.0], 1.0);
        let first = h.state().tables.shown()[0];
        let p = live(&h).procs.iter().find(|p| p.key.pid == first).unwrap().clone();
        h.get_by_label(&label(&p)).click();
        h.run();
        assert_eq!(h.state().tables.selected, Some(p.key));
        assert_eq!(h.state().shared.lock().unwrap().watch, Some(p.key));
        push(&h, |procs| procs.iter_mut().filter(|x| x.key == p.key).for_each(|x| x.cpu = 0.0));
        h.run();
        assert_ne!(h.state().tables.shown()[0], first);
        assert_eq!(h.state().tables.selected, Some(p.key));
        h.get_by_label("Kill");

        // Arrows only work when the table has focus, that is after clicking a row.
        let rows = h.state().tables.shown();
        let q = live(&h).procs.iter().find(|p| p.key.pid == rows[0]).unwrap().clone();
        h.get_by_label(&label(&q)).click();
        h.run();
        for (key, to) in [(Key::ArrowDown, 1), (Key::ArrowDown, 2), (Key::ArrowUp, 1), (Key::ArrowUp, 0)] {
            h.key_press(key);
            h.run();
            assert_eq!(h.state().tables.selected.map(|k| k.pid), Some(rows[to]), "{key:?}");
        }
        // Going past the bottom of the view scrolls the table along.
        for _ in 0..40 {
            h.key_press(Key::ArrowDown);
            h.run();
        }
        assert_eq!(h.state().tables.selected.map(|k| k.pid), Some(rows[40]));
        let far = live(&h).procs.iter().find(|p| p.key.pid == rows[40]).unwrap().clone();
        h.get_by_label(&label(&far));
        h.state_mut().tab = Tab::Machine;
        h.run();
        assert_eq!(h.state().shared.lock().unwrap().watch, None, "leaving the tab stops watching");
    }

    #[test]
    fn order_holds_while_the_mouse_moves() {
        let mut h = procs_app(Mach::with_history(fake(900)), [1440.0, 900.0], 1.0);
        let before = h.state().tables.shown();
        let last = *before.last().unwrap();
        let p = live(&h).procs.iter().find(|p| p.key.pid == before[2]).unwrap().clone();
        let at = h.get_by_label(&label(&p)).rect().center();
        h.hover_at(at);
        h.step();
        push(&h, |procs| {
            procs.iter_mut().filter(|x| x.key.pid == last).for_each(|x| x.cpu = 999.0);
            procs.retain(|x| x.key.pid != before[1]);
            let mut new = procs[0].clone();
            new.key.pid = 90_000;
            new.cpu = 500.0;
            procs.push(new);
        });
        h.hover_at(at + vec2(3.0, 0.0));
        h.step();
        let mut held = before.clone();
        held.push(90_000);
        assert_eq!(h.state().tables.shown(), held, "places held, dead row stays, new row at the bottom");
        assert_eq!(h.state().tables.cpu_of(last), Some(999.0), "numbers still update");
        // Once the mouse is still for over a second, sort again.
        h.run_steps(8);
        let after = h.state().tables.shown();
        assert_eq!(after[..2], [last, 90_000]);
        assert!(!after.contains(&before[1]));
    }

    fn settle(h: &mut App, text: &str) {
        for _ in 0..200 {
            std::thread::sleep(Duration::from_millis(5));
            h.step();
            if h.query_by_label(text).is_some() {
                return;
            }
        }
        panic!("not found: {text}");
    }

    #[test]
    fn actions_and_confirmation() {
        let mut h = procs_app(processes_m(), [1440.0, 900.0], 1.0);
        let p = proc_named(&live(&h), "rustc");
        let who = label(&p);
        let title = format!("Kill {who}?");
        // Enter right after the box opens is "Cancel", not the destructive button.
        h.get_by_label("Kill").click();
        h.run();
        h.get_by_label(&title);
        h.key_press(Key::Num3);
        h.run();
        assert!(h.state().tab == Tab::Procs);
        h.key_press(Key::Enter);
        h.run();
        assert!(h.query_by_label(&title).is_none());
        std::thread::sleep(Duration::from_millis(50));
        h.run();
        assert!(h.state().tables.shown().contains(&p.key.pid));
        assert!(h.query_by_label_contains("fake").is_none(), "Enter must not call an action");

        h.get_by_label("Kill").click();
        h.run();
        h.key_press(Key::Escape);
        h.run();
        assert!(h.query_by_label(&title).is_none());

        h.get_by_label("Kill").click();
        h.run();
        h.get_by_label(&format!("Kill {who}")).click();
        h.run();
        let want = format!("Could not kill {who}: fake {:?}", Action::Signal(p.key, Sig::Kill));
        settle(&mut h, &want);

        // TERM of an ordinary app and Nice go straight through.
        h.get_by_label("Terminate").click();
        h.run();
        settle(&mut h, &format!("Could not terminate {who}: fake {:?}", Action::Signal(p.key, Sig::Term)));
        h.get_by_label("Nice +").click();
        h.run();
        let want = format!("Could not change nice of {who} to 1: fake {:?}", Action::Renice(p.key, 1));
        settle(&mut h, &want);
        h.get_by_label("Pause").click();
        h.run();
        settle(&mut h, &format!("Could not pause {who}: fake {:?}", Action::Signal(p.key, Sig::Stop)));
        // The message goes away by itself after about 6 seconds.
        h.run_steps(30);
        assert!(h.query_by_label_contains("fake").is_none());

        push(&h, |procs| procs.iter_mut().filter(|x| x.key == p.key).for_each(|x| x.state = b'T'));
        h.run();
        h.get_by_label("Resume");
    }

    #[test]
    fn selected_process_dies() {
        let mut h = procs_app(processes_m(), [1440.0, 900.0], 1.0);
        let p = proc_named(&live(&h), "rustc");
        h.get_by_label("Kill").click();
        h.run();
        // The pid was reused by another process: `start` differs so they must not count as one.
        push(&h, |procs| procs.iter_mut().filter(|x| x.key == p.key).for_each(|x| x.key.start += 1));
        h.run();
        h.get_by_label("The process has already ended.");
        h.get_by_label(&format!("{} has ended.", label(&p)));
        assert!(h.query_by_label("Kill").is_none());
        assert!(h.query_by_label(&format!("Kill {}?", label(&p))).is_none());
    }

    #[test]
    fn rewound_dead_process_disables_buttons() {
        let mut m = rewound();
        let p = select(&mut m, "rustc");
        let mut h = procs_app(m, [1440.0, 900.0], 1.0);
        h.get_by_label("Kill");
        assert!(h.query_by_label("No longer running.").is_none());
        push(&h, |procs| procs.retain(|x| x.key != p.key));
        h.run();
        h.get_by_label("No longer running.");
        h.get_by_label("Kill").click();
        h.run();
        assert!(!h.state().tables.modal_open());
    }

    #[test]
    fn narrow_window_gives_the_filter_its_own_row() {
        // At 900 the history column is still on the left so the table
        // is narrow; 640 is the smallest window, with a history tab.
        for (w, own_row) in [(1440.0, false), (900.0, true), (640.0, true)] {
            let h = procs_app(processes_m(), [w, 480.0], 1.0);
            let (tab, filter) = (h.get_by_label("Compare").rect(), h.get_by_label("Filter").rect());
            assert_eq!(filter.top() >= tab.bottom(), own_row, "{w}");
            assert!(own_row || filter.left() > tab.right());
        }
        let mut h = procs_app(processes_m(), [640.0, 480.0], 1.0);
        h.get_by_label("Kill");
        if let Ok(path) = std::env::var("MACH_TMP_PNG") {
            h.render().unwrap().save(path).unwrap();
        }
    }

    // ---- Apps tab ----

    fn app_named(s: &Snapshot, key: &str) -> crate::model::App {
        s.apps.iter().find(|a| &*a.key == key).unwrap().clone()
    }

    fn apps_app<'a>(mut mach: Mach, size: [f32; 2], ppp: f32) -> App<'a> {
        mach.tab = Tab::Apps;
        // Fake function: returns exactly the action it got, touches no unit.
        mach.tables.act = |a| Err(format!("fake {a:?}"));
        let mach = Rc::new(RefCell::new(mach));
        let inner = mach.clone();
        let mut h = theme::testkit::harness(size, ppp).build_ui(move |ui| inner.borrow_mut().draw(ui));
        h.run();
        App { h, mach }
    }

    /// Push a new tick with an edited app list.
    fn push_apps(mach: &Mach, edit: impl FnOnce(&mut Vec<crate::model::App>)) {
        let mut shared = mach.shared.lock().unwrap();
        let mut s = shared.hist.live().unwrap().clone();
        s.seq += 1;
        let mut apps = s.apps.to_vec();
        edit(&mut apps);
        s.apps = apps.into();
        shared.hist.push(s);
    }

    fn edit_app(mach: &Mach, key: &str, edit: impl FnOnce(&mut crate::model::App)) {
        push_apps(mach, |apps| edit(apps.iter_mut().find(|a| &*a.key == key).unwrap()));
    }

    const CHROME: &str = "app:com.google.Chrome";

    /// Chrome is selected.
    fn apps_at() -> Mach {
        let mut m = Mach::with_history(fake(900));
        m.tables.apps.selected = Some(CHROME.into());
        m
    }

    fn open(h: &mut App, name: &str) {
        h.get_by_label(&format!("Expand {name}")).click();
        h.run();
    }

    #[test]
    fn snap_ui_apps_1440x900() {
        let mut h = apps_app(apps_at(), [1440.0, 900.0], 1.0);
        open(&mut h, "Google Chrome");
        h.remove_cursor();
        h.run();
        h.snapshot("snap_ui_apps_1440x900");
        // With watts the tooltip differs, and the two columns lacking coverage say so too.
        for (column, note) in [("Power", "Estimated"), ("Disk/s", "82%"), ("Net/s", "TCP only")] {
            let at = h.get_by_label(&format!("Sort by {column}")).rect().center();
            h.hover_at(at);
            h.run_steps(8);
            h.get_by_label_contains(note);
            h.remove_cursor();
            h.run_steps(8);
        }
    }

    #[test]
    fn snap_ui_apps_1100x800() {
        apps_app(apps_at(), [1100.0, 800.0], 0.84).snapshot("snap_ui_apps_1100x800");
    }

    #[test]
    fn snap_ui_apps_800x900() {
        apps_app(apps_at(), [800.0, 900.0], 1.0).snapshot("snap_ui_apps_800x900");
    }

    /// Smallest window, ffmpeg has a 50% limit and still uses 160%.
    fn ignored_limit_640<'a>() -> App<'a> {
        let mut h = apps_app(Mach::with_history(fake(900)), [640.0, 480.0], 1.0);
        edit_app(&h.mach.borrow(), "cmd:ffmpeg", |a| (a.quota, a.throttled) = (Some(50.0), 0.0));
        h.run();
        h
    }

    #[test]
    fn snap_ui_apps_640x480_ignored() {
        ignored_limit_640().h.snapshot("snap_ui_apps_640x480_ignored");
    }

    /// A fairly long name, with "×2": the tightest row.
    fn chrome_ignored_640<'a>() -> App<'a> {
        let mut h = apps_app(Mach::with_history(fake(900)), [640.0, 480.0], 1.0);
        edit_app(&h.mach.borrow(), CHROME, |a| (a.quota, a.throttled) = (Some(25.0), 0.0));
        h.run();
        h
    }

    #[test]
    fn snap_ui_apps_640x480_ignored_x2() {
        chrome_ignored_640().h.snapshot("snap_ui_apps_640x480_ignored_x2");
    }

    #[test]
    fn snap_vi_apps_640x480_ignored_x2() {
        assert!(crate::i18n::set("vi"));
        chrome_ignored_640().h.snapshot("snap_vi_apps_640x480_ignored_x2");
    }

    #[test]
    fn shortened_state_shows_in_full_on_hover() {
        // Beside the history column the name column is narrower than even in a 640 window.
        let mut h = apps_app(Mach::with_history(fake(900)), [1440.0, 900.0], 1.0);
        edit_app(&h.mach.borrow(), CHROME, |a| (a.quota, a.throttled) = (Some(25.0), 0.0));
        h.run();
        assert!(h.query_by_label("Google Chrome, 25% limit ignored").is_none());
        let row = h.get_by_label_contains("Expand Google Chrome").rect();
        h.hover_at(egui::pos2(row.right() + 30.0, row.center().y));
        h.run_steps(8);
        h.get_by_label("Google Chrome, 25% limit ignored");
    }

    #[test]
    fn filter_has_a_clear_button_and_focuses_anywhere() {
        let mut h = procs_app(Mach::with_history(fake(900)), [1440.0, 900.0], 1.0);
        assert!(h.query_by_label("Clear filter").is_none(), "no clear button before anything is typed");
        // Click right on the magnifier, outside the text part.
        let edit = h.get_by_label("Filter").rect();
        let at = egui::pos2(edit.left() - 12.0, edit.center().y);
        h.drag_at(at);
        h.drop_at(at);
        h.run();
        type_text(&mut h, "rustc");
        h.run();
        assert_eq!(h.state().tables.filter, "rustc");
        h.get_by_label("Clear filter").click();
        h.run();
        assert_eq!(h.state().tables.filter, "");
        assert!(h.get_by_label("Filter").is_focused(), "can type right after clearing");
    }

    #[test]
    fn context_menu_of_an_app() {
        let mut h = apps_app(Mach::with_history(fake(900)), [1440.0, 900.0], 1.0);
        let menu = |h: &mut App, app: &str| {
            h.get_by_label(&format!("App {app}")).click_secondary();
            h.run();
        };
        menu(&mut h, "Firefox");
        assert!(h.state().tables.apps.selected.is_none(), "opening the menu does not open the details pane");
        h.snapshot("snap_ui_menu_app");
        // While the menu is open keys do not fall through.
        assert_eq!(press(&mut h, Key::ArrowLeft), None);
        h.get_by_label("Show its processes").click();
        h.run();
        h.get_by_label("Collapse Firefox");
        assert!(h.query_by_label("Open in Processes").is_none(), "the menu closes after a choice");
        // Freezing an app with windows still asks, like the button in the details pane.
        menu(&mut h, "Firefox");
        h.get_by_label("Freeze").click();
        h.run();
        h.get_by_label("Freeze Firefox?");
        h.key_press(Key::Escape);
        h.run();
        // An app that cannot be limited has greyed buttons, clicking does nothing.
        menu(&mut h, "Linux kernel");
        h.get_by_label("End app").click();
        h.run();
        assert!(!h.state().tables.modal_open());
        h.key_press(Key::Escape);
        h.run();
        menu(&mut h, "Firefox");
        h.get_by_label("Open in Processes").click();
        h.run();
        h.run();
        assert!(h.state().tab == Tab::Procs);
        assert_eq!(h.state().tables.filter, "app=app:firefox");
    }

    #[test]
    fn context_menu_of_a_process_and_the_pane_close_button() {
        let mut h = procs_app(Mach::with_history(fake(900)), [1440.0, 900.0], 1.0);
        let p = proc_named(&live(&h), "rustc");
        h.get_by_label(&label(&p)).click_secondary();
        h.run();
        h.get_by_label("Kill").click();
        h.run();
        h.get_by_label(&format!("Kill rustc ({})?", p.key.pid));
        h.key_press(Key::Escape);
        h.run();
        assert_eq!(h.state().tables.selected, None);
        h.get_by_label(&label(&p)).click();
        h.run();
        h.get_by_label("Terminate");
        h.get_by_label("Close details").click();
        h.run();
        assert_eq!(h.state().tables.selected, None);
        assert!(h.query_by_label("Terminate").is_none());
    }

    /// However short or narrow the window, every action button stays fully on screen.
    #[test]
    fn action_buttons_stay_on_screen() {
        for code in ["en", "vi"] {
            assert!(crate::i18n::set(code));
            for sched in [false, true] {
                for size in [
                    [640.0, 480.0],
                    [700.0, 560.0],
                    [800.0, 900.0],
                    [900.0, 600.0],
                    [1000.0, 560.0],
                    [1100.0, 800.0],
                    [1440.0, 480.0],
                    [1440.0, 900.0],
                ] {
                    for tab in [Tab::Apps, Tab::Procs] {
                        let mut m = processes_m();
                        m.tables.apps.selected = Some(CHROME.into());
                        m.tab = tab;
                        if sched {
                            let mut shared = m.shared.lock().unwrap();
                            let mut s = shared.hist.live().unwrap().clone();
                            (s.seq, s.sys.sched_ext) = (s.seq + 1, Some("bpfland".into()));
                            shared.hist.push(s);
                        }
                        let h = app(m, size, 1.0);
                        let names: &[&str] = if tab == Tab::Apps {
                            &["No limit", "Freeze", "End app"]
                        } else {
                            &["Terminate", "Kill", "Pause", "Nice −", "Nice +"]
                        };
                        let screen = Rect::from_min_size(Pos2::ZERO, size.into());
                        for name in names {
                            let rect = h.get_by_label(tr(name)).rect();
                            assert!(screen.contains_rect(rect), "{code} sched={sched} {size:?} {name}: {rect:?}");
                        }
                    }
                }
            }
        }
    }

    /// Smallest size, with the details pane, the longest wording.
    #[test]
    fn snap_vi_pane_apps_640x480() {
        assert!(crate::i18n::set("vi"));
        apps_app(apps_at(), [640.0, 480.0], 1.0).snapshot("snap_vi_pane_apps_640x480");
    }

    #[test]
    fn snap_vi_pane_processes_640x480() {
        assert!(crate::i18n::set("vi"));
        procs_app(processes_m(), [640.0, 480.0], 1.0).snapshot("snap_vi_pane_processes_640x480");
    }

    #[test]
    fn esc_steps_back_and_delete_always_asks() {
        for tab in [Tab::Apps, Tab::Procs] {
            let mut m = Mach::with_history(fake(900));
            m.tables.filter = "chrome".into();
            let size = [1440.0, 900.0];
            let mut h = if tab == Tab::Apps { apps_app(m, size, 1.0) } else { procs_app(m, size, 1.0) };
            press(&mut h, Key::ArrowLeft);
            press(&mut h, Key::ArrowDown);
            let picked = |h: &App| match tab {
                Tab::Apps => h.state().tables.apps.selected.is_some(),
                _ => h.state().tables.selected.is_some(),
            };
            assert!(picked(&h));
            // Delete always asks, Esc in the box only closes the box.
            press(&mut h, Key::Delete);
            assert!(h.state().tables.modal_open());
            press(&mut h, Key::Escape);
            assert!(!h.state().tables.modal_open() && picked(&h));
            press(&mut h, Key::Escape);
            assert!(!picked(&h) && h.state().tables.filter == "chrome");
            assert!(press(&mut h, Key::Escape).is_some() && h.state().tables.filter.is_empty());
            assert_eq!(press(&mut h, Key::Escape), None);
            // With nothing selected Delete does nothing.
            press(&mut h, Key::Delete);
            assert!(!h.state().tables.modal_open());
        }
        // A locked app locks Delete too.
        let mut m = Mach::with_history(fake(900));
        m.tables.apps.selected = Some("kernel".into());
        let mut h = apps_app(m, [1440.0, 900.0], 1.0);
        press(&mut h, Key::Delete);
        assert!(!h.state().tables.modal_open());
    }

    /// While a menu is open rows stay put, Esc closes just that
    /// menu, and the result shows even with the details pane closed.
    #[test]
    fn menu_holds_rows_still_and_reports_the_result() {
        let mut h = procs_app(Mach::with_history(fake(900)), [1440.0, 900.0], 1.0);
        let order = h.state().tables.shown();
        let p = live(&h).procs.iter().find(|p| p.key.pid == order[3]).unwrap().clone();
        let open = |h: &mut App| {
            h.get_by_label(&label(&p)).click_secondary();
            h.run();
            let at = h.get_by_label("Terminate").rect().center();
            h.hover_at(at);
            h.run_steps(8);
        };
        open(&mut h);
        push(&h, |procs| procs.iter_mut().filter(|x| x.key == p.key).for_each(|x| x.cpu = 20.0));
        h.run();
        h.run_steps(8);
        assert_eq!(h.state().tables.shown(), order, "the menu is pointing at row 3");
        press(&mut h, Key::Escape);
        assert!(!egui::Popup::is_any_open(&h.ctx));
        h.remove_cursor();
        h.run_steps(8);
        assert_ne!(h.state().tables.shown(), order, "closing the menu sorts again");

        open(&mut h);
        h.get_by_label("Terminate").click();
        h.run_steps(1);
        std::thread::sleep(Duration::from_millis(50));
        h.run_steps(2);
        assert_eq!(h.state().tables.selected, None);
        let row = h.get_by_label_contains("Could not terminate").rect();
        assert!(row.bottom() <= 900.0 && row.top() > 860.0, "{row:?}");
    }

    #[test]
    fn menu_while_rewound_follows_the_present() {
        let m = rewound();
        edit_app(&m, "svc:syncthing", |a| a.frozen = true);
        let mut h = apps_app(m, [1440.0, 1400.0], 1.0);
        h.get_by_label_contains("App syncthing").click_secondary();
        h.run();
        h.get_by_label("Thaw");
        assert!(h.query_by_label("Freeze").is_none());
    }

    #[test]
    fn returning_to_live_moves_the_timeline_too() {
        for home in [true, false] {
            let mut h = keys_app(Mach::with_history(fake(3000)));
            press(&mut h, Key::ArrowLeft);
            for _ in 0..6 {
                h.hover_at(pos2(200.0, 500.0));
                h.step();
                h.event(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: vec2(0.0, -400.0),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Unknown,
                    modifiers: egui::Modifiers::NONE,
                });
                h.run_steps(6);
            }
            assert!(h.state().strata.scrolled());
            if home {
                press(&mut h, Key::Home);
            } else {
                h.get_by_label("Back to live").click();
                h.run();
            }
            assert!(h.state().sel.cursor.is_none() && !h.state().strata.scrolled());
        }
    }

    #[test]
    fn sorting_by_click_scrolls_back_to_the_top() {
        let mut h = apps_app(Mach::with_history(fake(900)), [1440.0, 640.0], 1.0);
        for _ in 0..19 {
            press(&mut h, Key::ArrowDown);
        }
        h.state_mut().tables.sort_apps(theme::Res::Mem);
        h.run();
        let first = h.state().tables.apps.shown()[0].clone();
        let name = app_named(&live(&h), &first).name.to_string();
        let row = h.get_by_label_contains(&format!("App {name}")).rect();
        let table = h.get_by_label("App table").rect();
        assert!(table.contains_rect(row), "{row:?} outside {table:?}");
    }

    /// The details pane is on the right when wide, below when narrow or short; the table always keeps a few rows.
    #[test]
    fn details_pane_follows_window_size() {
        for (size, side) in
            [([1900.0, 900.0], true), ([1840.0, 900.0], true), ([1440.0, 900.0], false), ([1900.0, 440.0], false)]
        {
            for tab in [Tab::Apps, Tab::Procs] {
                let mut m = processes_m();
                m.tables.apps.selected = Some("app:firefox".into());
                m.tab = tab;
                let h = app(m, size, 1.0);
                let table = h.get_by_label(if tab == Tab::Apps { "App table" } else { "Process table" }).rect();
                let close = h.get_by_label("Close details").rect();
                assert_eq!(close.left() > table.right(), side, "{size:?}");
                assert_eq!(close.top() > table.bottom(), !side, "{size:?}");
                assert!(table.height() >= 3.0 * 24.0, "{size:?}");
            }
        }
    }

    #[test]
    fn snap_vi_apps_640x480_ignored() {
        assert!(crate::i18n::set("vi"));
        ignored_limit_640().h.snapshot("snap_vi_apps_640x480_ignored");
    }

    /// One app limited, one frozen, watts not measurable, a row with more than 12 processes.
    #[test]
    fn snap_ui_apps_limited() {
        let mut m = Mach::with_history(fake(900));
        m.tables.apps.selected = Some("cmd:ffmpeg".into());
        {
            let mut shared = m.shared.lock().unwrap();
            let mut s = shared.hist.live().unwrap().clone();
            s.seq += 1;
            let mut apps = s.apps.to_vec();
            for a in &mut apps {
                a.watts = None;
                // LibreOffice is already frozen but at the bottom of the
                // table; add one high enough to be seen in the picture.
                a.frozen |= &*a.key == "app:code";
                if &*a.key == "cmd:ffmpeg" {
                    a.quota = Some(50.0);
                    a.n_procs = 57;
                    a.psi = [12.0, -1.0, 3.0];
                }
            }
            s.apps = apps.into();
            let mut procs = s.procs.to_vec();
            let one = procs.iter().find(|p| &*p.app == "cmd:ffmpeg").unwrap().clone();
            for i in 0..54 {
                let mut p = one.clone();
                p.key.pid = 5_000_000 + i;
                p.name = "ffmpeg-worker".into();
                p.cpu = i as f32 / 20.0;
                procs.push(p);
            }
            s.procs = procs.into();
            shared.hist.push(s);
        }
        let mut h = apps_app(m, [1440.0, 1500.0], 1.0);
        open(&mut h, "ffmpeg");
        h.get_by_label("and 45 more processes");
        h.get_by_label("App ffmpeg, limited to 50%");
        h.get_by_label("App Visual Studio Code, frozen");
        h.remove_cursor();
        h.run();
        h.snapshot("snap_ui_apps_limited");
        // Column header tooltip, verbatim from section 4.
        let at = h.get_by_label("Sort by Power").rect().center();
        h.hover_at(at);
        h.run_steps(8);
        h.get_by_label("Watts cannot be measured: RAPL needs root and the battery is not discharging. This is a share by CPU time.");
    }

    #[test]
    fn snap_ui_apps_locked() {
        let mut m = Mach::with_history(fake(900));
        m.tables.apps.selected = Some("svc:plasma-kwin_wayland".into());
        let mut h = apps_app(m, [1440.0, 900.0], 1.0);
        h.get_by_label("Part of your desktop session, touching it may kill your screen");
        h.snapshot("snap_ui_apps_locked");
    }

    #[test]
    fn snap_ui_confirm_app() {
        let m = apps_at();
        edit_app(&m, CHROME, |a| a.n_procs = 54);
        let mut h = apps_app(m, [1440.0, 900.0], 1.0);
        h.get_by_label("End app").click();
        h.run();
        h.get_by_label("End Google Chrome (54 processes)?");
        h.remove_cursor();
        h.run();
        h.snapshot("snap_ui_confirm_app");
    }

    const BUTTONS: [&str; 7] = ["25%", "50%", "100%", "200%", "No limit", "Freeze", "End app"];

    /// Click a button, then wait for the fake function's error message, that is the exact `Action` that was sent.
    fn sent(h: &mut App, button: &str, what: &str, action: Action) {
        h.get_by_label(button).click();
        h.run();
        settle(h, &format!("Could not {what}: fake {action:?}"));
    }

    #[test]
    fn buttons_send_the_right_action_with_live_data() {
        // Rewound: the numbers are from that moment but the target is the live snapshot.
        let mut m = rewound();
        m.tables.apps.selected = Some("app:firefox".into());
        let mut h = apps_app(m, [1440.0, 900.0], 1.0);
        let a = app_named(&live(&h), "app:firefox");
        for (label, q) in [("25%", Some(25)), ("50%", Some(50)), ("100%", Some(100)), ("200%", Some(200))] {
            let what = format!("limit Firefox to {}% CPU", q.unwrap());
            sent(&mut h, label, &what, Action::Quota(a.clone(), q));
        }
        sent(&mut h, "No limit", "remove the CPU limit of Firefox", Action::Quota(a.clone(), None));

        // Firefox has windows: freeze must ask, Enter lands on "Cancel".
        h.get_by_label("Freeze").click();
        h.run();
        h.get_by_label("Freeze Firefox?");
        h.get_by_label("Its windows will stop responding until you thaw it.");
        h.key_press(Key::Enter);
        h.run();
        assert!(!h.state().tables.modal_open());
        std::thread::sleep(Duration::from_millis(50));
        h.run();
        assert!(h.query_by_label_contains("not freeze").is_none());
        assert!(h.query_by_label_contains("Freeze(").is_none(), "Enter must not call an action");
        h.get_by_label("Freeze").click();
        h.run();
        let want = format!("Could not freeze Firefox: fake {:?}", Action::Freeze(a.clone(), true));
        h.get_by_label("Freeze Firefox").click();
        h.run();
        settle(&mut h, &want);

        // End always asks, neither Esc nor Enter sends anything.
        for key in [Key::Escape, Key::Enter] {
            h.get_by_label("End app").click();
            h.run();
            h.get_by_label("End Firefox (3 processes)?");
            h.key_press(key);
            h.run();
            assert!(!h.state().tables.modal_open());
            assert!(h.state().tables.apps.selected.is_some(), "Esc in the box keeps the selection");
        }
        h.get_by_label("End app").click();
        h.run();
        let want = format!("Could not end Firefox: fake {:?}", Action::End(a.clone()));
        h.get_by_label("End Firefox (3 processes)").click();
        h.run();
        settle(&mut h, &want);

        edit_app(&h.state(), "app:firefox", |a| a.frozen = true);
        h.run();
        // Rewound, but the buttons follow the present.
        let a = app_named(&live(&h), "app:firefox");
        sent(&mut h, "Thaw", "thaw Firefox", Action::Freeze(a, false));
    }

    #[test]
    fn sched_ext_limits_by_cores() {
        let mut m = Mach::with_history(fake(900));
        m.tables.apps.selected = Some("app:firefox".into());
        {
            let mut g = m.shared.lock().unwrap();
            let mut s = g.hist.live().unwrap().clone();
            s.sys.sched_ext = Some("bpfland".into());
            s.seq += 1;
            g.hist.push(s);
        }
        let mut h = apps_app(m, [1440.0, 900.0], 1.0);
        let a = app_named(&live(&h), "app:firefox");
        sent(&mut h, "1 core", "limit Firefox to 1 core", Action::Cores(a.clone(), 1));
        sent(&mut h, "4 cores", "limit Firefox to 4 cores", Action::Cores(a.clone(), 4));
        h.state_mut().tables.act = |_| Ok(());
        h.get_by_label("2 cores").click();
        h.run();
        settle(&mut h, "Limited Firefox to 2 cores.");
        h.get_by_label("App Firefox, limited to 2 cores");
        edit_app(&h.state(), "app:firefox", |a| a.cores = Some(2));
        h.run();
        h.get_by_label("App Firefox, limited to 2 cores");
        h.remove_cursor();
        h.run();
        h.snapshot("snap_ui_limit_by_cores");
        h.get_by_label("No limit").click();
        h.run();
        settle(&mut h, "Removed the CPU limit of Firefox.");
        h.get_by_label("App Firefox");
    }

    #[test]
    fn mach_in_a_limited_terminal_can_still_be_released() {
        let mut m = Mach::with_history(fake(900));
        m.tables.apps.selected = Some("app:org.kde.konsole".into());
        edit_app(&m, "app:org.kde.konsole", |a| a.cores = Some(1));
        let mut h = apps_app(m, [1440.0, 900.0], 1.0);
        let a = app_named(&live(&h), "app:org.kde.konsole");
        h.get_by_label("Freeze").click();
        h.run();
        assert!(!h.state().tables.modal_open(), "the other buttons stay locked");
        let what = "remove the CPU limit of Konsole";
        sent(&mut h, "No limit", what, Action::Quota(a, None));
    }

    #[test]
    fn freezing_without_a_window_does_not_ask() {
        let mut m = Mach::with_history(fake(900));
        m.tables.apps.selected = Some("svc:syncthing".into());
        let mut h = apps_app(m, [1440.0, 900.0], 1.0);
        let a = app_named(&live(&h), "svc:syncthing");
        sent(&mut h, "Freeze", "freeze syncthing", Action::Freeze(a, true));
    }

    #[test]
    fn locked_app_sends_nothing() {
        for (key, why) in [
            ("svc:plasma-kwin_wayland", "Part of your desktop session, touching it may kill your screen"),
            ("app:org.kde.konsole", "mach is running here"),
            ("sys:ollama", "Needs root"),
            ("kernel", "No systemd unit, so it cannot be controlled."),
        ] {
            let mut m = Mach::with_history(fake(900));
            m.tables.apps.selected = Some(key.into());
            let mut h = apps_app(m, [1440.0, 900.0], 1.0);
            h.get_by_label(why);
            for b in BUTTONS {
                h.get_by_label(b).click();
                h.run();
                assert!(!h.state().tables.modal_open(), "{key} {b}");
            }
            std::thread::sleep(Duration::from_millis(50));
            h.run();
            assert!(h.query_by_label_contains("fake").is_none(), "{key}");
        }
    }

    #[test]
    fn dialog_closes_when_guard_changes_or_app_ends() {
        for gone in [false, true] {
            let mut h = apps_app(apps_at(), [1440.0, 900.0], 1.0);
            h.get_by_label("End app").click();
            h.run();
            assert!(h.state().tables.modal_open());
            if gone {
                push_apps(&h.state(), |apps| apps.retain(|a| &*a.key != CHROME));
            } else {
                edit_app(&h.state(), CHROME, |a| a.guard = crate::model::Guard::Own);
            }
            h.run();
            assert!(!h.state().tables.modal_open());
            if gone {
                h.get_by_label("Google Chrome is no longer running.");
                h.get_by_label("No longer running.");
                h.get_by_label("End app").click();
                h.run();
                assert!(!h.state().tables.modal_open());
            } else {
                h.get_by_label("Closed the question about Google Chrome: mach is running here.");
            }
        }
    }

    #[test]
    fn expected_state_expires_after_6_seconds() {
        let mut m = Mach::with_history(fake(900));
        m.tables.apps.selected = Some("app:firefox".into());
        let mut h = apps_app(m, [1440.0, 1600.0], 1.0);
        h.state_mut().tables.act = |_| Ok(());
        h.get_by_label("50%").click();
        h.run();
        settle(&mut h, "Limited Firefox to 50% CPU.");
        h.get_by_label("App Firefox, limited to 50%");
        let t0 = h.ctx.input(|i| i.time);
        // Old numbers arrive (quota not read again yet): the expectation is still held.
        push_apps(&h.state(), |_| {});
        h.run();
        h.get_by_label("App Firefox, limited to 50%");
        while h.ctx.input(|i| i.time) - t0 < 4.5 {
            h.step();
        }
        h.get_by_label("App Firefox, limited to 50%");
        while h.ctx.input(|i| i.time) - t0 < 6.1 {
            h.step();
        }
        assert!(h.query_by_label_contains("limited to 50%").is_none());
        h.get_by_label("App Firefox");

        // Once the numbers read match the expectation, drop it at once: a change on the next tick shows.
        h.get_by_label("Freeze").click();
        h.run();
        h.get_by_label("Freeze Firefox").click();
        h.run();
        settle(&mut h, "Froze Firefox.");
        // LibreOffice in the fake data is frozen too.
        let frozen = |h: &App| h.query_all_by_label_contains(", frozen").count();
        assert_eq!(frozen(&h), 2);
        h.get_by_label("Thaw");
        edit_app(&h.state(), "app:firefox", |a| a.frozen = true);
        h.run();
        edit_app(&h.state(), "app:firefox", |a| a.frozen = false);
        h.run();
        assert_eq!(frozen(&h), 1);
    }

    #[test]
    fn open_a_row_then_jump_to_a_child_process() {
        let mut m = Mach::with_history(fake(900));
        // The filter box is hiding the child process, the tree has its parent collapsed.
        m.tables.filter = "chrome".into();
        m.tables.apps.selected = Some(CHROME.into());
        let mut h = apps_app(m, [1440.0, 900.0], 1.0);
        h.key_press(Key::Num2);
        h.run();
        h.state_mut().tables.filter.clear();
        h.key_press(Key::T);
        h.run();
        let parent = proc_named(&live(&h), "chrome");
        let kid = proc_named(&live(&h), "chrome_gpu");
        h.get_by_label(&format!("Collapse branch {}", parent.key.pid)).click();
        h.run();
        h.key_press(Key::Num1);
        h.run();
        open(&mut h, "Google Chrome");
        h.state_mut().tables.filter = "ram>5G".into();
        h.run();
        h.get_by_label(&label(&kid)).click();
        h.run();
        h.run();
        assert!(h.state().tab == Tab::Procs);
        assert_eq!(h.state().tables.selected, Some(kid.key));
        assert_eq!(h.state().tables.filter, "", "a filter hiding the target is cleared");
        assert!(h.state().tables.shown().contains(&kid.key.pid));
        // The selected row is inside the view.
        h.get_by_label(&label(&kid));
        assert_eq!(h.state().shared.lock().unwrap().watch, Some(kid.key));
    }

    #[test]
    fn more_processes_row_filters_by_app() {
        let m = Mach::with_history(fake(900));
        edit_app(&m, "app:code", |a| a.n_procs = 40);
        // Another app with exactly the same shown name: the Processes table must not mix in its processes.
        edit_app(&m, "app:firefox", |a| a.name = "Visual Studio Code".into());
        let mut h = apps_app(m, [1440.0, 900.0], 1.0);
        h.query_all_by_label("Expand Visual Studio Code")
            .max_by(|a, b| a.rect().top().total_cmp(&b.rect().top()))
            .unwrap()
            .click();
        h.run();
        h.get_by_label("and 37 more processes").click();
        h.run();
        h.run();
        assert!(h.state().tab == Tab::Procs);
        let mut shown = h.state().tables.shown();
        shown.sort_unstable();
        let want: Vec<i32> = live(&h).procs.iter().filter(|p| &*p.app == "app:code").map(|p| p.key.pid).collect();
        assert_eq!(shown, want);
        assert_eq!(h.state().tables.filter, "app=app:code");
    }

    #[test]
    fn app_selection_follows_key_and_keyboard() {
        let mut h = apps_app(Mach::with_history(fake(900)), [1440.0, 900.0], 1.0);
        h.get_by_label("App Firefox").click();
        h.run();
        let key = |h: &App| h.state().tables.apps.selected.clone().map(|k| k.to_string());
        assert_eq!(key(&h).as_deref(), Some("app:firefox"));
        // Moving within the table, it is still the same app.
        edit_app(&h.state(), "app:firefox", |a| a.cpu = 9999.0);
        h.run();
        h.run_steps(8);
        assert_eq!(key(&h).as_deref(), Some("app:firefox"));
        h.key_press(Key::Enter);
        h.run();
        h.get_by_label("Collapse Firefox");
        // Up and down arrows skip the child process rows.
        h.key_press(Key::ArrowDown);
        h.run();
        assert_ne!(key(&h).as_deref(), Some("app:firefox"));
        h.key_press(Key::ArrowUp);
        h.run();
        assert_eq!(key(&h).as_deref(), Some("app:firefox"));
        h.key_press(Key::Enter);
        h.run();
        h.get_by_label("Expand Firefox");
        h.key_press(Key::Escape);
        h.run();
        assert_eq!(key(&h), None);
        assert!(h.query_by_label("End app").is_none());
    }

    #[test]
    fn esc_in_the_filter_keeps_selection_and_sort_by_power() {
        let mut h = apps_app(apps_at(), [1440.0, 900.0], 1.0);
        h.key_press(Key::Slash);
        h.event(egui::Event::Text("/".into()));
        h.run();
        h.event(egui::Event::Text("fire".into()));
        h.run();
        h.get_by_label("App Firefox");
        assert!(h.query_by_label("App cargo").is_none());
        h.key_press(Key::Escape);
        h.run();
        assert_eq!(h.state().tables.filter, "");
        assert!(h.state().tables.apps.selected.is_some());
        // A hover tooltip must not swallow the click on a column header.
        let at = h.get_by_label("Sort by Power").rect().center();
        h.hover_at(at);
        h.run();
        h.get_by_label("Sort by Power").click();
        h.run();
        h.run_steps(8);
        let mut want = live(&h).apps.to_vec();
        want.sort_by(|a, b| b.watts.unwrap().total_cmp(&a.watts.unwrap()).then(a.key.cmp(&b.key)));
        let want: Vec<_> = want.into_iter().map(|a| a.key).collect();
        assert_eq!(h.state().tables.apps.shown(), want);
    }

    #[test]
    fn rewound_table_has_a_top_k_note() {
        let m = Mach::with_history(fake(900));
        let seq = {
            let mut shared = m.shared.lock().unwrap();
            // More than 32 apps so the history snapshot gets trimmed.
            let mut s = shared.hist.live().unwrap().clone();
            s.seq += 1;
            let mut apps = s.apps.to_vec();
            for i in 0..30 {
                apps.push(crate::model::App { key: format!("zz{i:02}").into(), ..Default::default() });
            }
            s.apps = apps.into();
            shared.hist.push(s.clone());
            s.seq
        };
        let mut m = m;
        m.sel.cursor = Some(seq);
        let h = apps_app(m, [1440.0, 900.0], 1.0);
        let (kept, rest) = {
            let shared = h.state().shared.clone();
            let shared = shared.lock().unwrap();
            let s = shared.hist.at_seq(seq).unwrap();
            (s.apps.len(), s.rest.apps)
        };
        assert!(rest > 0);
        h.get_by_label(&format!("Only the heaviest apps were kept for that moment ({kept}). Others: {rest}."));
    }

    /// A measurement, not a pass/fail check: `cargo test --release bench_draw_220_apps -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_draw_220_apps() {
        let m = Mach::with_history(fake(900));
        push_apps(&m, |apps| {
            let base = apps.clone();
            for i in apps.len()..220 {
                let mut a = base[i % base.len()].clone();
                a.key = format!("{}-{i:03}", a.key).into();
                apps.push(a);
            }
            apps.sort_by(|a, b| a.key.cmp(&b.key));
        });
        let shared = m.shared.clone();
        let mut tables = crate::tables::Tables::default();
        tables.apps.selected = Some(CHROME.into());
        let times = Rc::new(RefCell::new(Vec::<Duration>::new()));
        let inner = times.clone();
        let mut h = theme::testkit::harness([820.0, 784.0], 1.0).build_ui(move |ui| {
            let shared = shared.lock().unwrap();
            let s = shared.hist.live().unwrap();
            let start = std::time::Instant::now();
            tables.apps(ui, &shared.hist, s, None);
            inner.borrow_mut().push(start.elapsed());
        });
        h.run_steps(200);
        let mut times = times.borrow_mut();
        let first = times[0];
        let half = times.len() / 2;
        let mut rest = times.split_off(half);
        rest.sort_unstable();
        println!(
            "first frame {first:?}, unchanged data: median {:?}, p95 {:?}",
            rest[rest.len() / 2],
            rest[rest.len() * 95 / 100]
        );
    }

    /// Capture the interface with real numbers from the running machine, without opening a window (a real window steals
    /// focus). The pictures contain real process names so they only live in target/, never committed.
    /// `MACH_SHOT=90 cargo test --release real_pictures -- --ignored`
    #[test]
    #[ignore]
    fn real_pictures() {
        let secs: u64 = std::env::var("MACH_SHOT").ok().and_then(|v| v.parse().ok()).unwrap_or(20);
        let shared = Arc::new(Mutex::new(Shared::default()));
        crate::spawn("/".into(), shared.clone(), || {});
        std::thread::sleep(Duration::from_secs(secs));
        // Both palettes and the zoom levels of real screens, since
        // a light picture at 1x says nothing about a dark window.
        for (dark, size, ppp) in
            [(true, [1440.0, 900.0], 1.0), (false, [1440.0, 900.0], 1.0), (true, [1714.0, 2000.0], 0.84)]
        {
            theme::set_dark(dark);
            for (i, (tab, name)) in TABS.iter().enumerate().skip(1) {
                let mut mach = Mach::from_shared(shared.clone());
                mach.tab = *tab;
                let mut h = theme::testkit::harness(size, ppp).build_ui(move |ui| mach.draw(ui));
                h.run_ok();
                let file = format!("target/real-{}-{}-{i}.png", if dark { "dark" } else { "light" }, size[1]);
                h.render().unwrap().save(&file).unwrap();
                println!("{file}: {name}");
            }
        }
    }

    /// From this tick on the animation plays like live data, one tick per second.
    const LIVE_FROM: usize = 886;

    /// `fake(900)` as single snapshots, for the pictures in the README.
    fn fake_ticks() -> Vec<Snapshot> {
        let hist = fake(900);
        let mut all: Vec<Snapshot> = (0..900).rev().map(|back| hist.get(back).unwrap().clone()).collect();
        // The ring buffer keeps only the heaviest apps, even for the newest tick; the full snapshot is held separately.
        all[899] = hist.live().unwrap().clone();
        // The last ticks will be replayed as live snapshots so they need the full lists too.
        let full = all[899].clone();
        for s in &mut all[LIVE_FROM - 1..899] {
            let lost = full.apps.iter().filter(|a| s.apps.iter().all(|b| b.key != a.key));
            let mut apps: Vec<_> = s.apps.iter().chain(lost).cloned().collect();
            apps.sort_by(|a, b| a.key.cmp(&b.key));
            (s.apps, s.rest) = (apps.into(), Default::default());
        }
        all
    }

    fn history_of(all: &[Snapshot]) -> History {
        let mut hist = History::new();
        all.iter().for_each(|s| hist.push(s.clone()));
        hist
    }

    /// README pictures, fake data: stills go to `docs/media/`, each frame of the animation to `target/readme/`.
    /// `cargo test --release readme_pictures -- --ignored`, then join the frames with `docs/media/animate.sh`.
    #[test]
    #[ignore = "writes pictures, checks nothing"]
    fn readme_pictures() {
        std::fs::create_dir_all("docs/media").unwrap();
        let all = fake_ticks();
        for dark in [false, true] {
            theme::set_dark(dark);
            let tone = if dark { "dark" } else { "light" };
            for (tab, name) in
                [(Tab::Apps, "apps"), (Tab::Procs, "processes"), (Tab::Machine, "machine"), (Tab::Compare, "compare")]
            {
                let mut m = Mach::with_history(history_of(&all));
                match tab {
                    Tab::Apps => m.tables.apps.selected = Some(CHROME.into()),
                    Tab::Procs => {
                        select(&mut m, "rustc");
                        m.shared.lock().unwrap().detail.as_mut().unwrap().cwd = "/home/lan/src/mach".into();
                    }
                    Tab::Compare => m.sel.a = Some(780),
                    _ => {}
                }
                m.tab = tab;
                app(m, [1440.0, 900.0], 1.5).render().unwrap().save(format!("docs/media/{name}-{tone}.png")).unwrap();
            }

            let dir = format!("target/readme/{tone}");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let feed = all[LIVE_FROM..].iter().cloned().collect();
            let mut film = Film { list: String::new(), n: 0, now: 1.0, dir, feed, next: 1.5 };
            let mut m = Mach::with_history(history_of(&all[..LIVE_FROM]));
            m.strata.motion = true;
            m.tab = Tab::Apps;
            let mut h = apps_app(m, [1440.0, 900.0], 1.0);
            h.input_mut().focused = true;
            let rest = pos2(1000.0, 560.0);
            h.hover_at(rest);
            film.hold(&mut h, 3.45);
            // Click the CPU thermal throttling episode, then drag back to before it.
            let (hot, before) = (pos2(150.0, 430.0), pos2(150.0, 700.0));
            film.glide(&mut h, rest, hot, 9);
            h.drag_at(hot);
            film.hold(&mut h, 1.6);
            film.glide(&mut h, hot, before, 22);
            film.hold(&mut h, 1.4);
            h.drop_at(before);
            let home = h.get_by_label("Back to live").rect().center();
            film.glide(&mut h, before, home, 9);
            film.hold(&mut h, 0.3);
            h.drag_at(home);
            h.drop_at(home);
            film.hold(&mut h, 1.6);
            // ffmpeg drops the duration of the last frame unless it is repeated.
            film.list += &format!("file '{:03}.png'\n", film.n - 1);
            std::fs::write(format!("{}/list.txt", film.dir), &film.list).unwrap();
        }
    }

    /// The animation's frames and the list of durations for `ffmpeg -f concat`.
    struct Film {
        list: String,
        n: usize,
        now: f64,
        dir: String,
        feed: std::collections::VecDeque<Snapshot>,
        next: f64,
    }

    impl Film {
        fn shot(&mut self, h: &mut App, secs: f64) {
            if self.now >= self.next {
                self.next += 1.0;
                h.state().shared.lock().unwrap().hist.push(self.feed.pop_front().expect("out of data"));
            }
            h.input_mut().time = Some(self.now);
            h.step();
            h.render().unwrap().save(format!("{}/{:03}.png", self.dir, self.n)).unwrap();
            self.list += &format!("file '{:03}.png'\nduration {secs}\n", self.n);
            self.now += secs;
            self.n += 1;
        }

        fn hold(&mut self, h: &mut App, secs: f64) {
            (0..(secs / 0.05).round() as usize).for_each(|_| self.shot(h, 0.05));
        }

        fn glide(&mut self, h: &mut App, from: Pos2, to: Pos2, steps: usize) {
            for i in 1..=steps {
                let t = i as f32 / steps as f32;
                h.hover_at(from + (to - from) * (t * t * (3.0 - 2.0 * t)));
                self.shot(h, 0.05);
            }
        }
    }

    /// Look for memory leaks by fast forwarding: really collect, diagnose, record history and paint on this machine for
    /// twice the history capacity, adding one short-lived process per tick. Once history is full, RAM must stay flat.
    /// `cargo test --release memory_is_flat -- --ignored --nocapture`, about four minutes.
    #[test]
    #[ignore]
    fn memory_is_flat_once_history_is_full() {
        use crate::history::CAP;
        let anon = || {
            let s = std::fs::read_to_string("/proc/self/status").unwrap();
            let kb =
                s.lines().find_map(|l| l.strip_prefix("RssAnon:")?.trim().strip_suffix(" kB")?.parse::<f64>().ok());
            kb.unwrap() / 1024.0
        };
        let shared = Arc::new(Mutex::new(Shared::default()));
        let mut mach = Mach::from_shared(shared.clone());
        let mut h = theme::testkit::harness([1440.0, 900.0], 1.0).build_ui(move |ui| mach.draw(ui));
        let mut c = crate::collect::Collector::new(std::path::Path::new("/"));
        let mut kids = std::collections::VecDeque::new();
        let mut full = 0.0;
        for i in 1..=2 * CAP {
            kids.push_back(std::process::Command::new("sleep").arg("1").spawn().unwrap());
            if kids.len() > 60 {
                let _ = kids.pop_front().unwrap().wait();
            }
            let mut s = c.tick(1000.0 + i as f64, 1_766_600_000 + i as i64);
            {
                let mut g = shared.lock().unwrap();
                s.verdict = crate::diagnose::diagnose(&s, g.hist.leak());
                g.hist.push(s);
            }
            h.step();
            if i % 20 == 0 {
                h.render().unwrap();
            }
            if i % (CAP / 6) == 0 {
                let hist = shared.lock().unwrap().hist.bytes() as f64 / 1048576.0;
                println!("{i:>6} snapshot: RssAnon {:.1} MiB, history {hist:.1} MiB", anon());
            }
            // Allow a quarter of the capacity for the allocator to settle.
            if i == CAP + CAP / 4 {
                full = anon();
            }
        }
        kids.iter_mut().for_each(|k| _ = k.wait());
        let grown = anon() - full;
        assert!(grown < 4.0, "history is full but RAM still grew {grown:.1} MiB");
    }

    // ---- Multiple languages ----

    /// Run a screen in the pseudo language and collect every text: accessibility labels and text painted directly.
    fn texts(h: &Harness<'_>, out: &mut std::collections::BTreeSet<String>) {
        use egui_kittest::kittest::NodeT;
        fn shape(s: &egui::Shape, out: &mut std::collections::BTreeSet<String>) {
            match s {
                egui::Shape::Text(t) => {
                    out.insert(t.galley.job.text.clone());
                }
                egui::Shape::Vec(v) => v.iter().for_each(|s| shape(s, out)),
                _ => {}
            }
        }
        h.output().shapes.iter().for_each(|c| shape(&c.shape, out));
        for n in h.root().children_recursive() {
            let n = n.accesskit_node();
            // Each TextRun is one line after wrapping, cutting brackets
            // in two; the parent node already has the whole sentence.
            if n.role() == egui::accesskit::Role::TextRun {
                continue;
            }
            out.extend(n.label());
            out.extend(n.value());
        }
    }

    /// The text outside every pair of square brackets, that is the part that did not go through `tr`.
    fn bare(s: &str) -> String {
        let mut depth = 0usize;
        s.chars()
            .filter(|&c| match c {
                '[' => {
                    depth += 1;
                    false
                }
                ']' => {
                    depth = depth.saturating_sub(1);
                    false
                }
                _ => depth == 0,
            })
            .collect()
    }

    /// Text that comes from the monitored machine, not from the interface.
    fn data(s: &Snapshot) -> Vec<String> {
        let mut v: Vec<String> = Vec::new();
        for p in s.procs.iter() {
            v.extend([&p.name, &p.cmd, &p.user, &p.app].map(|x| x.to_string()));
        }
        for a in s.apps.iter() {
            // Fixed app names are interface text: they must not count
            // as data, anywhere `display_name` is forgotten must show.
            if crate::apps::display_name(&a.key, &a.name) == a.name.as_ref() {
                v.push(a.name.to_string());
            }
            v.push(a.key.to_string());
            v.extend(a.units.iter().map(|u| u.name.to_string()));
        }
        let sys = &s.sys;
        v.push(sys.cpu.model.to_string());
        v.extend(sys.disks.iter().map(|d| d.name.to_string()));
        v.extend(sys.mounts.iter().flat_map(|m| [&m.at, &m.dev, &m.fs].map(|x| x.to_string())));
        v.extend(sys.nets.iter().map(|n| n.name.to_string()));
        v.extend(sys.gpus.iter().map(|g| g.name.to_string()));
        v.extend(sys.sensors.iter().map(|t| t.label.to_string()));
        v
    }

    #[test]
    fn pseudo_language_finds_no_untranslated_text() {
        crate::i18n::tests::set_pseudo();
        let mut seen = std::collections::BTreeSet::new();
        let big = [1440.0, 2560.0];

        for tab in [Tab::Machine, Tab::Compare] {
            for mach in [Mach::with_history(fake(900)), rewound(), Mach::with_history(live_at(130))] {
                let mut m = mach;
                m.tab = tab;
                texts(&app(m, big, 1.0), &mut seen);
            }
        }
        texts(&app(machine_tab(Mach::with_history(History::new())), big, 1.0), &mut seen);
        // Compare tab: only A, B older than A, A equal to B, the two meanings of None, no data yet.
        for m in [
            compare_m(Some(770), None),
            compare_m(Some(880), Some(770)),
            compare_m(Some(880), Some(880)),
            two_meanings_of_none(),
        ] {
            texts(&app(m, big, 1.0), &mut seen);
        }
        let mut empty = Mach::with_history(History::new());
        empty.tab = Tab::Compare;
        texts(&app(empty, big, 1.0), &mut seen);
        // Shortcut sheet, key tooltips of tabs and buttons, event marks, filter box.
        let mut h = keys_app(machine_tab(Mach::with_history(fake(900))));
        type_text(&mut h, "?");
        texts(&h, &mut seen);
        type_text(&mut h, "?");
        press(&mut h, Key::Num1);
        for tab in ["[Apps]", "[Compare]", "[Filter]"] {
            let at = h.get_by_label(tab).rect().center();
            h.hover_at(at);
            h.run_steps(8);
            texts(&h, &mut seen);
        }
        let at = h.query_all_by_label_contains("[Event at ").next().unwrap().rect().center();
        h.hover_at(at);
        h.run_steps(8);
        texts(&h, &mut seen);
        let mut h = keys_app(rewound());
        let at = h.get_by_label("[Back to live]").rect().center();
        h.hover_at(at);
        h.run_steps(8);
        texts(&h, &mut seen);
        // Hover all over the history column: zoom buttons, then each column's header, surface strip and body.
        let mut h = app(rewound(), [1440.0, 900.0], 1.0);
        let mut spots: Vec<Pos2> = ["[Show a longer time]", "[Show a shorter time]"]
            .iter()
            .map(|l| h.get_by_label(l).rect().center())
            .collect();
        for lane in ["[CPU] ", "[Memory] ", "[GPU] ", "[Disk] ", "[Network] ", "[Waiting] "] {
            let at = h.query_all_by_label_contains(lane).next().expect(lane).rect().center();
            spots.extend([at, pos2(at.x, 160.0), pos2(at.x, 500.0)]);
        }
        for at in spots {
            h.hover_at(at);
            h.run_steps(8);
            texts(&h, &mut seen);
        }

        // Apps table: each kind of app selected, including ones with locked buttons; hover the column headers.
        for k in [CHROME, "cmd:ffmpeg", "svc:plasma-kwin_wayland", "app:org.kde.konsole", "sys:ollama", "kernel"] {
            let mut m = Mach::with_history(fake(900));
            m.tables.apps.selected = Some(k.into());
            let mut h = apps_app(m, big, 1.0);
            h.key_press(Key::Enter);
            h.run();
            texts(&h, &mut seen);
        }
        let mut m = rewound();
        m.tables.apps.selected = Some("app:firefox".into());
        let mut h = apps_app(m, big, 1.0);
        texts(&h, &mut seen);
        let heads: Vec<Pos2> = h.query_all_by_label_contains("[Sort by ").map(|n| n.rect().center()).collect();
        assert!(heads.len() >= 8, "column headers not found: {}", heads.len());
        for at in heads {
            h.hover_at(at);
            h.run_steps(8);
            texts(&h, &mut seen);
        }
        h.remove_cursor();
        h.run_steps(8);
        // Confirm box and the message after an action.
        for button in ["[Freeze]", "[End app]"] {
            h.get_by_label(button).click();
            h.run();
            texts(&h, &mut seen);
            h.key_press(Key::Escape);
            h.run();
        }
        h.get_by_label("50%").click();
        h.run();
        std::thread::sleep(Duration::from_millis(100));
        h.run_steps(4);
        texts(&h, &mut seen);

        // Processes table: details pane, tree, filter with no match, confirm box, dead process.
        for name in ["rustc", "wireplumber"] {
            let mut m = Mach::with_history(fake(900));
            let p = select(&mut m, name);
            let mut h = procs_app(m, big, 1.0);
            texts(&h, &mut seen);
            for button in ["[Kill]", "[Terminate]"] {
                h.get_by_label(button).click();
                h.run();
                texts(&h, &mut seen);
                // rustc takes Terminate without asking: Esc then closes the details pane.
                if h.state().tables.modal_open() {
                    h.key_press(Key::Escape);
                    h.run();
                }
            }
            h.key_press(Key::T);
            h.run();
            texts(&h, &mut seen);
            h.get_by_label("[Kill]").click();
            h.run();
            push(&h, |procs| procs.retain(|x| x.key != p.key));
            h.run();
            texts(&h, &mut seen);
        }
        let mut m = rewound();
        select(&mut m, "rustc");
        texts(&procs_app(m, big, 1.0), &mut seen);
        let mut m = Mach::with_history(fake(900));
        m.tables.filter = "user:lan cpu>abc".into();
        texts(&procs_app(m, big, 1.0), &mut seen);
        let mut m = Mach::with_history(fake(900));
        m.tables.filter = "no-such-thing".into();
        texts(&procs_app(m, big, 1.0), &mut seen);

        // Apps with fixed names: selected row, details pane, confirm box, "part of …" of a child process.
        for k in ["session:2", "kernel"] {
            let mut m = Mach::with_history(fake(900));
            m.tables.apps.selected = Some(k.into());
            let mut h = apps_app(m, big, 1.0);
            h.key_press(Key::Enter);
            h.run();
            texts(&h, &mut seen);
            let child = live(&h).procs.iter().find(|p| &*p.app == k).unwrap().clone();
            let mut m = Mach::with_history(fake(900));
            select(&mut m, &child.name);
            let mut h = procs_app(m, big, 1.0);
            texts(&h, &mut seen);
            h.get_by_label("[Kill]").click();
            h.run();
            texts(&h, &mut seen);
        }
        // `data` recognises fixed names by their changing when translated, so here the language must not be English.
        assert!(crate::i18n::set("vi"));

        let full = fake(900);
        let mut known = data(full.live().unwrap());
        // The fake details pane from `select`, and the fake action function.
        known.extend(
            [
                "/usr/lib/rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin/",
                "/home/lan/source code/mach",
                "/user.slice/user-1000.slice/user@1000.service/app.slice/",
                "kernel.service",
                "no-such-thing",
                "user:lan cpu>abc",
                // Apps made up in `two_meanings_of_none`.
                "late",
                "lan",
                "root",
            ]
            .map(String::from),
        );
        known.sort_by_key(|s| std::cmp::Reverse(s.len()));
        known.retain(|s| s.len() > 1);
        // Brands, codes and language names, unit symbols, mark names and key names: the same in every language.
        let same = ["EN", "B", "KiB", "MiB", "GiB", "TiB", "K", "M", "G", "W", "C", "s", "ms", "GHz"];
        let keys = ["A", "D", "T", "PgUp", "PgDn", "Home", "Esc", "Shift", "Enter", "Delete"];
        let left: Vec<String> = seen
            .iter()
            .filter(|s| {
                let mut rest = bare(s);
                for d in &known {
                    rest = rest.replace(d.as_str(), " ");
                }
                rest.split(|c: char| !c.is_alphabetic())
                    .any(|w| w.chars().count() > 0 && !same.contains(&w) && !keys.contains(&w))
            })
            .cloned()
            .collect();
        // Values filled into placeholders sit inside the brackets of
        // their sentence, so fixed names need brackets of their own.
        for name in [crate::apps::KERNEL, "Login session 2"] {
            let raw: Vec<_> =
                seen.iter().filter(|s| s.match_indices(name).any(|(i, _)| !s[..i].ends_with('['))).collect();
            assert!(raw.is_empty(), "{name:?} did not go through display_name: {raw:#?}");
        }
        assert!(seen.len() > 300, "collected too little text: {}", seen.len());
        assert!(left.is_empty(), "{} texts did not go through tr: {left:#?}", left.len());
    }

    /// The label of the button that opens a row, in the current language.
    fn open_vi(h: &mut App, name: &str) {
        h.get_by_label(&crate::i18n::trf("Expand {name}", &[("name", &name)])).click();
        h.run();
        h.remove_cursor();
        h.run();
    }

    #[test]
    fn snap_vi_apps() {
        assert!(crate::i18n::set("vi"));
        let mut h = apps_app(apps_at(), [1440.0, 900.0], 1.0);
        open_vi(&mut h, "Google Chrome");
        h.snapshot("snap_vi_apps");
    }

    #[test]
    fn snap_vi_processes() {
        assert!(crate::i18n::set("vi"));
        procs_app(processes_m(), [1440.0, 900.0], 1.0).snapshot("snap_vi_processes");
    }

    #[test]
    fn snap_vi_machine() {
        assert!(crate::i18n::set("vi"));
        snap("snap_vi_machine", machine_tab(Mach::with_history(fake(900))), [1440.0, 900.0], 1.0);
    }

    #[test]
    fn snap_vi_confirm() {
        assert!(crate::i18n::set("vi"));
        let mut m = Mach::with_history(fake(900));
        select(&mut m, "wireplumber");
        let mut h = procs_app(m, [1440.0, 900.0], 1.0);
        h.get_by_label(crate::i18n::tr("Kill")).click();
        h.run();
        h.snapshot("snap_vi_confirm");
    }

    fn open_lang_menu(h: &mut Harness<'_>) {
        h.get_by_label(&crate::i18n::lang().code.to_uppercase()).click();
        h.run();
        h.get_by_label("Tiếng Việt");
    }

    #[test]
    fn snap_ui_language_list() {
        let mut h = app(machine_tab(Mach::with_history(fake(900))), [1440.0, 900.0], 1.0);
        open_lang_menu(&mut h);
        h.snapshot("snap_ui_language_list");
        // Esc closes the list, nothing changes.
        h.key_press(Key::Escape);
        h.run();
        assert!(h.query_by_label("Tiếng Việt").is_none());
    }

    #[test]
    fn snap_ui_language_list_crit() {
        let mut h = app(machine_tab(Mach::with_history(live_at(130))), [800.0, 600.0], 1.0);
        open_lang_menu(&mut h);
        h.snapshot("snap_ui_language_list_crit");
    }

    /// A screen in mid use: filtered, selected, row open, scrolled, rewound.
    fn in_use<'a>(tab: Tab) -> App<'a> {
        use crate::i18n::trf;
        let mut m = rewound();
        m.tab = tab;
        (m.sel.a, m.sel.b) = (Some(650), Some(880));
        m.tables.filter = "ram>10M".into();
        let m = Rc::new(RefCell::new(m));
        let inner = m.clone();
        let mut h = theme::testkit::harness([1440.0, 700.0], 1.0).build_ui(move |ui| inner.borrow_mut().draw(ui));
        h.run();
        let mut h = App { h, mach: m };
        match tab {
            Tab::Apps => {
                h.get_by_label(&trf("App {name}", &[("name", &"Google Chrome")])).click();
                h.run();
                h.key_press(Key::ArrowRight);
                h.run();
                for _ in 0..25 {
                    h.key_press(Key::ArrowDown);
                    h.run();
                }
            }
            Tab::Procs => {
                let first = h.state().tables.shown()[0];
                let p = live(&h).procs.iter().find(|p| p.key.pid == first).unwrap().clone();
                h.get_by_label(&label(&p)).click();
                h.run();
                for _ in 0..30 {
                    h.key_press(Key::ArrowDown);
                    h.run();
                }
            }
            _ => {
                let at = pos2(1000.0, 400.0);
                h.hover_at(at);
                h.event(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: vec2(0.0, -250.0),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Unknown,
                    modifiers: egui::Modifiers::NONE,
                });
                h.run();
            }
        }
        h.remove_cursor();
        h.run();
        h
    }

    /// Changing language while running must give exactly the screen of starting in that language, losing no work.
    #[test]
    fn switching_language_live_equals_a_fresh_start() {
        for tab in [Tab::Apps, Tab::Procs, Tab::Machine, Tab::Compare] {
            assert!(crate::i18n::set("vi"));
            let want = in_use(tab).render().unwrap();
            assert!(crate::i18n::set("en"));
            let mut h = in_use(tab);
            let before = h.render().unwrap();
            let kept = |h: &App| {
                let m = h.state();
                let marks = (m.sel.cursor, m.sel.a, m.sel.b);
                (marks, m.tables.selected, m.tables.apps.selected.clone(), m.tables.filter.clone())
            };
            let was = kept(&h);
            // The real configuration is never touched; here write to a temp directory to check that the click saves.
            assert!(h.state().lang_file.is_none());
            let dir = std::env::temp_dir().join(format!("mach-switch-{}", std::process::id()));
            h.state_mut().lang_file = Some(dir.join("lang"));
            open_lang_menu(&mut h);
            h.get_by_label("Tiếng Việt").click();
            let titled = |h: &App| {
                let cmds = &h.output().viewport_output[&egui::ViewportId::ROOT].commands;
                cmds.contains(&egui::ViewportCommand::Title("mạch".into()))
            };
            assert!((0..4).any(|_| {
                h.step();
                titled(&h)
            }));
            h.run();
            h.remove_cursor();
            h.run();
            assert_eq!(crate::i18n::lang().code, "vi");
            assert_eq!(std::fs::read_to_string(dir.join("lang")).unwrap(), "vi\n");
            std::fs::remove_dir_all(&dir).unwrap();
            assert!(was == kept(&h), "{:?}", was.3);
            let got = h.render().unwrap();
            assert!(before != want, "the two languages must differ");
            if got != want {
                let dir = std::env::temp_dir();
                got.save(dir.join("mach-got.png")).unwrap();
                want.save(dir.join("mach-want.png")).unwrap();
                panic!("tab {}: pictures differ, see {}/mach-{{got,want}}.png", tab as u8, dir.display());
            }
        }
    }

    // ---- Dark colors ----

    /// Every tab in mid use, switch colors by key then by button, both ways: the frame right
    /// after the press must already match, pixel for pixel, starting with that palette. A
    /// mismatch means something kept old colors (history column image, laid out text, style).
    #[test]
    fn switching_theme_live_equals_a_fresh_start() {
        for tab in [Tab::Apps, Tab::Procs, Tab::Machine, Tab::Compare] {
            theme::set_dark(true);
            let night = in_use(tab).render().unwrap();
            theme::set_dark(false);
            let mut h = in_use(tab);
            let day = h.render().unwrap();
            assert!(day != night);
            // `key_press` queues the release too so `step` runs two frames
            // and a mixed-color frame slips by. `key_down` runs one.
            h.key_down(Key::D);
            h.step();
            assert!(theme::dark() && h.render().unwrap() == night, "tab {}: D key", tab as u8);
            assert_eq!(h.ctx.theme(), egui::Theme::Dark);
            h.key_up(Key::D);
            h.get_by_label("Switch to light colors").click();
            h.run();
            h.remove_cursor();
            h.run();
            assert!(!theme::dark() && h.render().unwrap() == day, "tab {}: button", tab as u8);
            assert_eq!(h.ctx.theme(), egui::Theme::Light);
        }
    }

    #[test]
    fn chosen_theme_is_remembered_and_beats_the_desktop() {
        let mut h = keys_app(Mach::with_history(fake(900)));
        assert_eq!(h.state().theme_file, None, "a test never has a real file");
        let dir = std::env::temp_dir().join(format!("mach-theme-{}", std::process::id()));
        let file = dir.join("mach/theme");
        h.state_mut().theme_file = Some(file.clone());
        for on in [true, false] {
            press(&mut h, Key::D);
            let saved = std::fs::read_to_string(&file).unwrap();
            assert_eq!((theme::dark(), dark_on(Some(&saved), || !on)), (on, on), "{saved:?}");
        }
        std::fs::remove_dir_all(dir).unwrap();
        for system in [true, false] {
            assert_eq!(dark_on(None, || system), system);
            assert_eq!(dark_on(Some("broken"), || system), system);
        }
        for (reply, on) in
            [("v v u 1\n", true), ("v u 1\n", true), ("v v u 2\n", false), ("v v u 11\n", false), ("", false)]
        {
            assert_eq!(prefers_dark(reply.as_bytes()), on, "{reply:?}");
        }
        // Holding the key switches only once, no flashing with key
        // repeat. An even count, so per-repeat switching ends light.
        for _ in 0..4 {
            h.key_down(Key::D);
        }
        h.run();
        assert!(theme::dark());
        h.key_up(Key::D);
        press(&mut h, Key::D);
        h.key_press_modifiers(egui::Modifiers::CTRL, Key::D);
        h.run();
        assert!(!theme::dark(), "Ctrl+D is not D");
        // While typing in the filter box, D is a letter.
        type_text(&mut h, "/");
        h.run();
        press(&mut h, Key::D);
        assert!(!theme::dark());
    }

    /// Needs a real desktop session, only asks: `cargo test --release desktop_color_scheme -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn desktop_color_scheme() {
        let t = std::time::Instant::now();
        println!("desktop prefers dark: {}, asking took {:?}", system_dark(), t.elapsed());
    }

    #[test]
    fn snap_dark_apps() {
        theme::set_dark(true);
        let mut m = apps_at();
        m.tables.apps.selected = Some("app:firefox".into());
        apps_app(m, [1440.0, 900.0], 1.0).snapshot("snap_dark_apps");
    }

    #[test]
    fn snap_dark_confirm() {
        theme::set_dark(true);
        let mut m = Mach::with_history(fake(900));
        select(&mut m, "wireplumber");
        let mut h = procs_app(m, [1440.0, 900.0], 1.0);
        h.get_by_label("Kill").click();
        h.run();
        h.snapshot("snap_dark_confirm");
    }

    #[test]
    fn snap_dark_crit() {
        theme::set_dark(true);
        snap("snap_dark_crit", machine_tab(Mach::with_history(live_at(130))), [1440.0, 900.0], 1.0);
    }

    #[test]
    fn snap_dark_compare() {
        theme::set_dark(true);
        snap("snap_dark_compare", compare_m(Some(770), None), [1440.0, 900.0], 1.0);
    }

    // ---- Motion ----

    fn frame_at(h: &mut App, at: f64) {
        h.input_mut().time = Some(at);
        h.step();
    }

    fn set_window(h: &mut App, minimized: bool, occluded: bool) {
        let info = h.input_mut().viewports.entry(egui::ViewportId::ROOT).or_default();
        (info.minimized, info.occluded) = (Some(minimized), Some(occluded));
    }

    /// Whether any shape takes up space. The Harness inserts an empty rectangle as background by itself.
    fn painted(h: &App) -> bool {
        h.output().shapes.iter().any(|s| s.shape.visual_bounding_rect().is_positive())
    }

    fn delay(h: &App) -> Duration {
        h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay
    }

    #[test]
    fn minimized_or_covered_draws_nothing_and_skips_catch_up() {
        for (minimized, occluded) in [(true, false), (false, true)] {
            let mut h = keys_app(Mach::with_history(fake(900)));
            h.state_mut().strata.motion = true;
            frame_at(&mut h, 5.0);
            assert!(painted(&h));
            set_window(&mut h, minimized, occluded);
            push(&h, |_| {});
            frame_at(&mut h, 6.0);
            assert!(!painted(&h), "nothing is painted while hidden");
            assert!(delay(&h) > Duration::from_secs(60), "no repaint is scheduled while hidden");
            // Shown again: only one tick newer than the one painted, still no catching up.
            set_window(&mut h, false, false);
            frame_at(&mut h, 7.0);
            assert!(painted(&h));
            // egui asks for a few frames by itself to rebuild the layout. If
            // 33 ms is still scheduled after that, a beat is catching up.
            for at in [7.01, 7.02, 7.03] {
                frame_at(&mut h, at);
            }
            assert!(delay(&h) > Duration::from_millis(100), "{:?}", delay(&h));
        }
    }

    #[test]
    fn reduced_motion_follows_kde_and_the_app_choice_wins() {
        let kde = |v: &str| format!("[General]\nx=1\n[KDE]\ncontrast=4\nAnimationDurationFactor={v}\n");
        assert!(motion_on(None, false, None));
        assert!(!motion_on(None, false, Some(&kde("0"))));
        assert!(!motion_on(None, false, Some(&kde("0.0"))));
        assert!(motion_on(None, false, Some(&kde("0.5"))));
        assert!(motion_on(None, false, Some(&kde("junk"))));
        assert!(
            motion_on(None, false, Some("[KDE][$i]\n[Other]\nAnimationDurationFactor=0\n")),
            "another group does not count"
        );
        assert!(motion_on(Some("on\n"), false, Some(&kde("0"))));
        assert!(!motion_on(None, true, None), "no GPU");
        assert!(motion_on(Some("on"), true, None));
        assert!(!motion_on(Some("off\n"), false, None));
        assert!(!motion_on(Some("broken"), false, Some(&kde("0"))), "a broken file counts as no choice");
    }

    #[test]
    fn m_key_toggles_motion_and_is_remembered() {
        let mut h = keys_app(Mach::with_history(fake(900)));
        h.state_mut().strata.motion = true;
        // Tests never have a real file: until one is assigned nothing is written.
        assert_eq!(h.state().motion_file, None);
        let dir = std::env::temp_dir().join(format!("mach-motion-{}", std::process::id()));
        let file = dir.join("mach/motion");
        h.state_mut().motion_file = Some(file.clone());
        for (on, text) in [(false, "off\n"), (true, "on\n")] {
            press(&mut h, Key::M);
            assert_eq!(h.state().strata.motion, on);
            assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
        }
        // While typing in the filter box, M is a letter.
        type_text(&mut h, "/");
        h.run();
        assert!(h.ctx.text_edit_focused());
        press(&mut h, Key::M);
        assert!(h.state().strata.motion);
        std::fs::remove_dir_all(dir).unwrap();
    }

    // ---- Clicking the verdict strip ----

    /// `fake(900)` plus a new tick with a verdict pointing at `focus`.
    fn verdict_of(focus: &str) -> Mach {
        let m = machine_tab(Mach::with_history(fake(900)));
        {
            let mut shared = m.shared.lock().unwrap();
            let mut s = shared.hist.live().unwrap().clone();
            s.seq += 1;
            s.verdict.focus = Some(focus.into());
            shared.hist.push(s);
        }
        m
    }

    #[test]
    fn clicking_the_verdict_opens_the_app() {
        let mut m = verdict_of(CHROME);
        // The filter box is hiding the target, so it must be cleared.
        m.tables.filter = "firefox".into();
        let mut h = keys_app(m);
        let link = h.get_by_label("Show Google Chrome in Apps");
        let at = link.rect().center();
        h.hover_at(at);
        h.run_steps(8);
        assert_eq!(h.output().platform_output.cursor_icon, egui::CursorIcon::PointingHand);
        h.get_by_role_and_label(egui::Role::Button, "Show Google Chrome in Apps").click();
        h.run();
        h.run();
        assert!(h.state().tab == Tab::Apps);
        assert_eq!(h.state().tables.apps.selected.as_deref(), Some(CHROME));
        assert_eq!(h.state().tables.filter, "");
        h.get_by_label("App Google Chrome");
        // The language button and the clock are not in the click area.
        h.state_mut().tab = Tab::Machine;
        h.run();
        h.get_by_label("EN").click();
        h.run();
        h.get_by_label("Tiếng Việt");
        assert!(h.state().tab == Tab::Machine);
    }

    #[test]
    fn verdict_is_not_clickable_without_a_target() {
        for focus in [None, Some("app:missing")] {
            let m = focus.map_or_else(|| machine_tab(Mach::with_history(History::new())), verdict_of);
            let h = keys_app(m);
            assert!(h.query_by_label_contains("in Apps").is_none(), "{focus:?}");
        }
    }

    #[test]
    fn rewound_verdict_follows_the_cursor() {
        let mut m = verdict_of("app:firefox");
        // The live verdict points at Firefox; the cross-section points at Chrome.
        let past = {
            let shared = m.shared.lock().unwrap();
            let mut s = shared.hist.at_seq(900).unwrap().clone();
            s.verdict.focus = Some(CHROME.into());
            s
        };
        let mut hist = History::new();
        hist.push(past);
        {
            let shared = m.shared.lock().unwrap();
            hist.push(shared.hist.live().unwrap().clone());
        }
        m.shared.lock().unwrap().hist = hist;
        m.sel.cursor = Some(900);
        let h = keys_app(m);
        h.get_by_label("Show Google Chrome in Apps");
    }

    /// History stands on the left for the full height, the table on the
    /// right with enough room. In a narrow window history is a tab.
    #[test]
    fn history_on_the_left_table_on_the_right() {
        for (size, ppp, rows) in [
            ([640.0, 480.0], 1.0, 12.0),
            ([900.0, 600.0], 1.0, 17.0),
            ([1440.0, 900.0], 1.0, 31.0),
            ([1714.0, 2000.0], 0.84, 76.0),
        ] {
            for tab in [Tab::Apps, Tab::Procs] {
                let mut m = Mach::with_history(fake(900));
                m.tab = tab;
                let h = app(m, size, ppp);
                let table = h.get_by_label(if tab == Tab::Apps { "App table" } else { "Process table" }).rect();
                assert!(table.height() >= rows * 24.0, "{size:?}: the table is only {} tall", table.height());
                assert_eq!(h.query_by_label("History").is_some(), size[0] < NARROW);
                let Some(time) = h.query_by_label("Timeline").map(|n| n.rect()) else {
                    assert!(size[0] < NARROW && table.width() >= size[0] - 8.0);
                    continue;
                };
                assert!(
                    size[0] >= NARROW && time.right() < table.left() && table.width() >= size[0] * 0.55,
                    "{size:?}"
                );
                assert!((time.bottom() - size[1]).abs() < 1.0, "{time:?}");
            }
        }
        let mut h = app(machine_tab(Mach::with_history(fake(900))), [800.0, 900.0], 1.0);
        h.get_by_label("History").click();
        h.run();
        assert!(h.get_by_label("Timeline").rect().width() > 700.0);
        // Clicking the number at the top of a column goes to the table, already sorted.
        h.query_all_by_label_contains("Memory 95%").next().unwrap().click();
        h.run();
        h.get_by_label("App table");
        assert!(h.query_by_label("Timeline").is_none());
    }

    /// Smallest window: A and B get a row each, the table must keep at least 8 rows.
    #[test]
    fn snap_vi_compare_640x480() {
        assert!(crate::i18n::set("vi"));
        snap("snap_vi_compare_640x480", compare_m(Some(770), None), [640.0, 480.0], 1.0);
    }

    /// Stepping back and then forward by key until live, the history column must return to the present too.
    #[test]
    fn returning_to_live_by_key_moves_the_history_too() {
        for w in [800.0, 900.0, 1440.0] {
            let mut h = apps_app(Mach::with_history(fake(3000)), [w, 900.0], 1.0);
            if w < NARROW {
                h.state_mut().tab = Tab::History;
                h.run();
            }
            for k in [3, 6, 12, 20] {
                (0..k).for_each(|_| assert!(minute(&mut h, Key::ArrowLeft).is_some()));
                (0..=k).for_each(|_| _ = minute(&mut h, Key::ArrowRight));
                assert_eq!(h.state().sel.cursor, None);
                assert!(!h.state().strata.scrolled(), "width {w}, {k} minutes: stuck in the past");
            }
        }
    }

    /// Clicking a resource at the top of the history column must
    /// show that column in the table, however narrow the window.
    #[test]
    fn clicking_a_resource_shows_its_column() {
        for w in [640.0, 899.0, 900.0, 1024.0, 1125.0, 1280.0, 1365.0, 1440.0, 1900.0] {
            for (track, col) in
                [("CPU", "CPU"), ("Memory", "RAM"), ("GPU", "GPU"), ("Disk", "Disk/s"), ("Network", "Net/s")]
            {
                let mut h = apps_app(Mach::with_history(fake(30)), [w, 900.0], 1.0);
                if w < NARROW {
                    h.state_mut().tab = Tab::History;
                    h.run();
                }
                let top = |n: &egui_kittest::Node<'_>| (64.0..180.0).contains(&n.rect().top());
                h.query_all_by_label_contains(&format!("{track} ")).find(top).expect(track).click();
                h.run();
                assert!(
                    h.query_by_label(&format!("Sort by {col}")).is_some(),
                    "width {w}: sorted by {col} but it is not shown"
                );
            }
        }
    }

    /// A name or command line cut off in the Processes table must be fully readable on hover.
    #[test]
    fn hovering_a_clipped_process_shows_it_in_full() {
        let mut h = procs_app(Mach::with_history(fake(900)), [900.0, 900.0], 1.0);
        let p = proc_named(&live(&h), "rustc");
        let at = h.get_by_label(&label(&p)).rect().left_center() + vec2(100.0, 0.0);
        h.hover_at(at);
        h.run_steps(12);
        h.get_by_label(&format!("{}\n{}", p.name, p.cmd));
    }

    /// Resize across both thresholds with a menu or dialog open: they stay inside the window and still work.
    #[test]
    fn resize_while_a_menu_or_dialog_is_open() {
        for size in [[1100.0, 700.0], [800.0, 600.0], [640.0, 480.0]] {
            let screen = Rect::from_min_size(Pos2::ZERO, size.into());
            let mut h = procs_app(Mach::with_history(fake(900)), [1440.0, 900.0], 1.0);
            let p = proc_named(&live(&h), "rustc");
            h.get_by_label(&label(&p)).click_secondary();
            h.run();
            h.set_size(size.into());
            h.run();
            if let Some(kill) = h.query_by_label("Kill") {
                assert!(screen.contains_rect(kill.rect()), "{size:?}: menu outside {:?}", kill.rect());
            }

            let mut h = procs_app(processes_m(), [1440.0, 900.0], 1.0);
            h.get_by_label("Kill").click();
            h.run();
            let ask = format!("Kill {}?", label(&p));
            h.get_by_label(&ask);
            h.set_size(size.into());
            h.run();
            assert!(screen.contains_rect(h.get_by_label(&ask).rect()), "{size:?}: dialog outside");
            press(&mut h, Key::Escape);
            assert!(h.query_by_label(&ask).is_none(), "{size:?}: Esc did not close the dialog");
        }
    }
}
