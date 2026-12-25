use super::*;
use crate::fake::fake;
use crate::model::ProcKey;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use std::cell::RefCell;
use std::ops::{Deref, DerefMut};
use std::rc::Rc;

struct State {
    strata: Strata,
    sel: Sel,
    hist: History,
    picked: Option<Res>,
}

struct Ui {
    h: Harness<'static>,
    state: Rc<RefCell<State>>,
}

impl Ui {
    fn state(&self) -> std::cell::RefMut<'_, State> {
        self.state.borrow_mut()
    }
}

impl Deref for Ui {
    type Target = Harness<'static>;
    fn deref(&self) -> &Self::Target {
        &self.h
    }
}

impl DerefMut for Ui {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.h
    }
}

fn harness(size: [f32; 2], ppp: f32, hist: History) -> Ui {
    let state = Rc::new(RefCell::new(State { strata: Strata::default(), sel: Sel::default(), hist, picked: None }));
    let shared = state.clone();
    let mut h = theme::testkit::harness(size, ppp).build_ui(move |ui| {
        let s = &mut *shared.borrow_mut();
        s.picked = s.strata.show(ui, &s.hist, &mut s.sel).or(s.picked);
    });
    h.run();
    Ui { h, state }
}

fn wide(n: usize) -> Ui {
    harness([636.0, 848.0], 1.0, fake(n))
}

// The harness leaves an 8 margin, a 64 header and a 56 surface strip: ground at y = 128, bottom at y = 840.
const GROUND: f32 = 128.0;

// At this size: P at x 64..224, E at 232..392, five resource columns from 402, 44 apart.
#[test]
fn geometry_matches_the_constants_above() {
    let kinds: Vec<CoreKind> = fake(1).live().unwrap().sys.cpu.cores.iter().map(|c| c.kind).collect();
    let rect = Rect::from_min_size(pos2(8.0, 8.0), vec2(620.0, 832.0));
    let plan = Plan::new(rect, &kinds, 1.0);
    assert_eq!((plan.body_top(), plan.pitch, plan.cores().min), (GROUND, 10.0, 64.0));
    assert!(plan.right <= rect.right());
}

/// Every column lies within the given width, in order, without overlapping.
#[test]
fn columns_fit_the_given_width() {
    for n in [0, 1, 4, 8, 32, 128, 600] {
        let kinds: Vec<CoreKind> = (0..n).map(|i| if i < n / 2 { CoreKind::P } else { CoreKind::E }).collect();
        for ppp in [0.75, 0.84, 1.0, 1.25, 2.0] {
            for width in [379.0, 611.0, 640.0, 759.0, 899.0] {
                let plan = Plan::new(Rect::from_min_size(Pos2::ZERO, vec2(width, 800.0)), &kinds, ppp);
                let cols: Vec<Rangef> = plan.cols().collect();
                assert_eq!(plan.tracks.len(), 5);
                assert!(
                    plan.tracks.iter().all(|t| t.2 >= 20.0),
                    "{n} cores, {width}, {ppp}: resource column too narrow"
                );
                assert!(cols.windows(2).all(|w| w[0].max < w[1].min), "{n} cores, {width}, {ppp}: {cols:?}");
                assert!(plan.right <= width, "{n} cores, {width}, {ppp}: overflows to {}", plan.right);
            }
        }
    }
}

#[test]
fn fresh_start_zooms_in_until_the_user_adjusts() {
    // 712 pixels: at 8 px per tick 89 ticks fit, at 4 px 178.
    assert_eq!([1, 89, 90, 178, 179, 3600].map(|n| auto_zoom(n, 712.0)), [0, 0, 1, 1, 2, 2]);
    let mut h = wide(60);
    assert_eq!(h.state().strata.zoom, 0);
    h.get_by_label("Show a longer time").click();
    h.run();
    for _ in 0..3 {
        next(&mut h.state().hist);
        h.run();
    }
    assert_eq!(h.state().strata.zoom, 1, "once the user adjusts it, it no longer changes by itself");
    for want in [0, 0] {
        h.get_by_label("Show a shorter time").click();
        h.run();
        assert_eq!(h.state().strata.zoom, want);
    }
}

#[test]
fn clicking_a_total_returns_its_resource() {
    let mut h = wide(900);
    let mid = |i: usize| 402.0 + 44.0 * i as f32 + 18.0;
    for (x, want) in
        [(200.0, Res::Cpu), (mid(0), Res::Mem), (mid(1), Res::Gpu), (mid(2), Res::Disk), (mid(3), Res::Net)]
    {
        h.state().picked = None;
        let at = pos2(x, 40.0);
        h.drag_at(at);
        h.drop_at(at);
        h.run();
        assert_eq!(h.state().picked, Some(want));
        assert_eq!(h.state().sel.cursor, None);
    }
}

fn click(h: &mut Ui, dy: f32) -> Option<u64> {
    h.state().sel.cursor = None;
    h.run();
    let p = pos2(200.0, GROUND + dy);
    h.drag_at(p);
    h.drop_at(p);
    h.run();
    h.state().sel.cursor
}

fn wheel(h: &mut Ui, unit: egui::MouseWheelUnit, dy: f32, modifiers: egui::Modifiers) {
    h.hover_at(pos2(200.0, GROUND + 101.0));
    h.event(egui::Event::MouseWheel {
        unit,
        delta: vec2(0.0, dy),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
        modifiers,
    });
    // Smooth scrolling lasts more frames than the limit of `run`.
    h.run_steps(30);
}

fn scroll(h: &mut Ui, dy: f32) {
    wheel(h, egui::MouseWheelUnit::Point, dy, egui::Modifiers::NONE);
}

fn next(hist: &mut History) {
    let mut s = hist.live().unwrap().clone();
    s.seq += 1;
    s.wall += 1;
    hist.push(s);
}

#[test]
fn cells_become_an_image() {
    // ncpu = 3, two rows, the last cell missing.
    let img = cells_to_image(&[0, 254, 255, 0, 254], 3, 2);
    assert_eq!(img.resolution(), [3, 2]);
    let low = Color32::from_rgb(0xDF, 0xE8, 0xED);
    let high = Color32::from_rgb(0x0E, 0x1A, 0x37);
    let paper = Color32::from_rgb(0xDF, 0xE1, 0xD9);
    assert_eq!(img.pixels(), [low, high, paper, low, high, paper]);
    assert_eq!(cells_to_image(&[], 0, 0).resolution(), [1, 1]);
}

#[test]
fn consecutive_runs() {
    let on = [true, true, false, true, false, false, true];
    assert_eq!(runs(7, |i| on[i]), [(0, 2), (3, 4), (6, 7)]);
    assert!(runs(0, |_| true).is_empty());
}

#[test]
fn rows_and_seq() {
    // seq 11..=103, merged by 5: top group 20 = {100..=103}, oldest group 2 = {11..=14}.
    let v = View { g0: 20, per: 5, px: 1, newest: 103, oldest: 11 };
    assert_eq!(v.seq_of_row(0), Some(103));
    assert_eq!(v.seq_of_row(1), Some(99));
    assert_eq!(v.seq_of_row(18), Some(14));
    assert_eq!(v.seq_of_row(19), None);
    assert_eq!(v.seq_of_row(u64::MAX), None);
    assert_eq!((v.row_of(103), v.row_of(99), v.row_of(11), v.row_of(105)), (Some(0), Some(1), Some(18), None));
    // A row is 2 PHYSICAL px: at ppp 0.75, 8 points are 6 pixels, so row 3.
    let v = View { px: 2, ..v };
    assert_eq!((v.row_at(8.0, 0.75), v.row_at(-4.0, 1.0), v.row_at(3.9, 1.0)), (3, 0, 1));
}

#[test]
fn narrow_column_format() {
    let k = 1024.0;
    let cases = [(0.0, "0"), (f32::NAN, "0"), (850.0 * k, "850K"), (4.2 * k * k, "4.2M"), (12.0 * k * k, "12M")];
    for (v, want) in cases {
        assert_eq!(short(v), want);
    }
    assert_eq!(short(1000.0 * k), "1.0M");
    assert_eq!(nice_max(0.0), MIB);
    assert_eq!(nice_max(1.1 * MIB), 2.0 * MIB);
    assert_eq!(nice_max(37.0 * MIB), 50.0 * MIB);
    assert_eq!(nice_max(f32::INFINITY), MIB);
    assert_eq!(short(nice_max(700.0 * MIB)), "1.0G");
}

#[test]
fn click_finds_seq_at_every_zoom() {
    // (level, seq when following the present, seq after scrolling 201 px into the past), click 101 px below ground.
    // fake(3600) has seq 1..=3600. Level 5 stops when it scrolls to the oldest row (g0 = 711).
    let cases = [(0, 3588, 3563), (1, 3575, 3525), (2, 3550, 3450), (3, 3499, 3298), (4, 3399, 2997), (5, 3099, 3054)];
    let mut h = wide(3600);
    for (zoom, live, scrolled) in cases {
        {
            let s = &mut *h.state();
            (s.strata.zoom, s.strata.chosen, s.strata.top, s.sel.cursor) = (zoom, true, None, None);
        }
        h.run();
        assert_eq!(click(&mut h, 101.0), Some(live), "level {zoom}");
        h.state().sel.cursor = None;
        scroll(&mut h, -201.0);
        assert_eq!(click(&mut h, 101.0), Some(scrolled), "level {zoom} after scrolling");
    }
}

#[test]
fn dragging_sets_the_cursor() {
    let mut h = wide(900);
    h.drag_at(pos2(200.0, GROUND + 1.0));
    h.run();
    assert_eq!(h.state().sel.cursor, Some(900));
    h.hover_at(pos2(200.0, GROUND + 201.0));
    h.run();
    assert_eq!(h.state().sel.cursor, Some(800));
    // Dragging up past the ground: stops at the present.
    h.hover_at(pos2(200.0, 20.0));
    h.run();
    assert_eq!(h.state().sel.cursor, Some(900));
    h.drop_at(pos2(200.0, 20.0));
    h.run();
    // Dragging past the bottom: stops at the last visible row (row 355), no jump to a hidden place.
    h.drag_at(pos2(200.0, GROUND + 1.0));
    h.hover_at(pos2(200.0, 2000.0));
    h.run();
    assert_eq!(h.state().sel.cursor, Some(900 - 355));
    h.drop_at(pos2(200.0, 2000.0));
    h.run();
    assert!(h.get_by_label("Timeline").rect().top() == GROUND);
    // A click on the column head does not set the cursor.
    h.state().sel.cursor = None;
    h.drag_at(pos2(200.0, 30.0));
    h.drop_at(pos2(200.0, 30.0));
    h.run();
    assert_eq!(h.state().sel.cursor, None);
}

#[test]
fn new_beat_does_not_make_content_jump() {
    // Scrolled without a cursor: the same place on screen is still the same seq.
    let mut h = wide(900);
    scroll(&mut h, -201.0);
    for _ in 0..3 {
        next(&mut h.state().hist);
    }
    h.run();
    assert_eq!(click(&mut h, 101.0), Some(750));
    // Dropping the cursor goes back to live: the present must show, even though the view had been scrolled.
    h.state().sel.cursor = None;
    h.run();
    assert!(!h.state().strata.scrolled());
    // Scrolling back to the present follows it again.
    scroll(&mut h, -201.0);
    assert!(h.state().strata.scrolled());
    scroll(&mut h, 2000.0);
    next(&mut h.state().hist);
    h.run();
    assert_eq!(click(&mut h, 1.0), Some(904));

    // A cursor pins the view; dropping the cursor follows again.
    next(&mut h.state().hist);
    h.run();
    assert_eq!(h.state().strata.view((1, 905)).g0, 904);
    h.state().sel.cursor = None;
    h.run();
    assert_eq!(h.state().strata.view((1, 905)).g0, 905);

    // A cursor no longer in the history is dropped.
    h.state().sel.cursor = Some(5000);
    h.run();
    assert_eq!(h.state().sel.cursor, None);

    // Set from outside to a hidden place (the PgUp key, say): scrolls it to the middle of the screen.
    h.state().sel.cursor = Some(100);
    h.run();
    assert_eq!(h.state().strata.view((1, 905)).g0, 100 + 356 / 2);
}

#[test]
fn ctrl_scroll_zooms() {
    let mut h = wide(900);
    let ctrl = egui::Modifiers::COMMAND;
    let notch = |h: &mut Ui, dy| {
        wheel(h, egui::MouseWheelUnit::Line, dy, ctrl);
        h.state().strata.zoom
    };
    assert_eq!(notch(&mut h, -1.0), 3);
    assert_eq!(notch(&mut h, -1.0), 4);
    assert_eq!(notch(&mut h, 1.0), 3);
    for want in [2, 1, 0, 0] {
        assert_eq!(notch(&mut h, 1.0), want);
    }
    assert!(h.state().strata.top.is_none(), "zooming while following the present keeps following");

    // Cursor pinned, zoom in: the seq under the mouse (row 50 of level 2 is 850) stays put, dropping the cursor still
    // follows.
    h.state().strata.zoom = 2;
    h.state().sel.cursor = Some(880);
    h.run();
    assert_eq!(notch(&mut h, 1.0), 1);
    {
        let s = h.state();
        let v = s.strata.view((1, 900));
        assert_eq!(v.seq_of_row(v.row_at(101.0, 1.0)), Some(850));
    }
    h.state().sel.cursor = None;
    h.run();
    assert!(h.state().strata.top.is_none());
}

#[test]
fn rebuilds_only_when_data_changes() {
    let mut h = wide(900);
    let n = h.state().strata.builds;
    h.hover_at(pos2(100.0, 300.0));
    h.run();
    h.hover_at(pos2(300.0, 500.0));
    h.run();
    assert_eq!(h.state().strata.builds, n);
    next(&mut h.state().hist);
    h.run();
    assert_eq!(h.state().strata.builds, n + 1);
    scroll(&mut h, -101.0);
    assert!(h.state().strata.builds > n + 1);
}

#[test]
fn tooltip_text() {
    let hist = fake(900);
    // age 130: the throttling stretch, core 7 is a P core.
    let s = hist.at_seq(770).unwrap();
    let k = &s.sys.cpu.cores[7];
    let lines = tip(&Hit::Core(7), std::iter::once(s), 1).lines;
    let want = format!("{}, core 7 (P), {:.0}%, 2.4 GHz, {}°C", theme::clock(s.wall), k.busy, k.temp.unwrap());
    assert_eq!(lines, [(want, primary()), ("This core is throttling from heat".into(), danger())]);
    // Several ticks merged: take the busiest tick, matching the cell color.
    let group: Vec<&Snapshot> = (801..=805).map(|q| hist.at_seq(q).unwrap()).collect();
    let best = group.iter().map(|s| s.sys.cpu.cores[3].busy).fold(0.0, f32::max);
    let lines = tip(&Hit::Core(3), group.into_iter(), 5).lines;
    assert!(lines[0].0.contains(&format!(", {best:.0}%,")), "{}", lines[0].0);
    assert_eq!(lines.last().unwrap().0, "Highest of 5 samples");
    // A track takes the highest tick too, since the line is the max of the group.
    let group: Vec<&Snapshot> = (801..=805).map(|q| hist.at_seq(q).unwrap()).collect();
    let top = group.iter().map(|s| disk(s).0 + disk(s).1).fold(0.0, f32::max);
    let best = group.iter().find(|s| disk(s).0 + disk(s).1 == top).unwrap();
    let lines = tip(&Hit::Track(Track::Disk), group.iter().copied(), 5).lines;
    let want = format!("Disk read {}, write {}", theme::rate(disk(best).0), theme::rate(disk(best).1));
    assert!(lines[0].0.ends_with(&want), "{}", lines[0].0);
    // A gap tick makes up no numbers.
    let gap = hist.at_seq(900 - 221).unwrap();
    assert!(tip(&Hit::Track(Track::Mem), std::iter::once(gap), 1).lines[0].0.ends_with("asleep or stalled"));
    assert!(tip(&Hit::Core(99), std::iter::once(s), 1).lines.is_empty());
}

/// Hovering from a column with short names to one with long names: on the very first frame a name must not overlap
/// a number.
#[test]
fn tooltip_never_overlaps_on_a_new_column() {
    let mut h = wide(900);
    h.hover_at(pos2(100.0, 100.0));
    h.run();
    h.hover_at(pos2(466.0, 100.0));
    h.step();
    let rows = top_rows(h.state().hist.live().unwrap(), &Hit::Track(Track::Gpu));
    assert!(rows.len() > 1);
    for r in rows {
        let (name, value) = (h.get_by_label(&r.name).rect(), h.get_by_label(&r.value).rect());
        assert!(name.right() + 8.0 <= value.left(), "{}: {name} overlaps {value}", r.name);
    }
}

fn proc(pid: i32, name: &str, cpu: f32, last_cpu: u16) -> Proc {
    Proc { key: ProcKey { pid, start: 1 }, name: name.into(), cpu, last_cpu, ..Default::default() }
}

/// Tick 770 of `fake(900)` with a hand written process list, so the numbers in a test can be worked out by hand.
fn with_procs(procs: Vec<Proc>) -> Snapshot {
    let mut s = fake(900).at_seq(770).unwrap().clone();
    s.procs = procs.into();
    s
}

fn rows_of(t: &Tip) -> Vec<(&str, &str, bool)> {
    t.top
        .as_ref()
        .map_or_else(Vec::new, |rows| rows.iter().map(|r| (r.name.as_str(), r.value.as_str(), r.here)).collect())
}

#[test]
fn processes_by_core() {
    // Sorted by %CPU, ties by pid. Below 1% and NaN are dropped. Only 5 are kept.
    let s = with_procs(vec![
        proc(10, "alfa", 50.0, 3),
        proc(11, "beta", 120.0, 0),
        proc(12, "gama", 50.0, 3),
        proc(13, "delta", 0.9, 3),
        proc(14, "nan", f32::NAN, 3),
        proc(15, "epsilon", 30.0, 3),
        proc(16, "zeta", 20.0, 5),
        proc(17, "eta", 10.0, 3),
    ]);
    let t = tip(&Hit::Core(3), std::iter::once(&s), 1);
    assert_eq!(
        rows_of(&t),
        [
            ("beta", "120%", false),
            ("alfa", "50%", true),
            ("gama", "50%", true),
            ("epsilon", "30%", true),
            ("zeta", "20%", false),
        ]
    );
}

#[test]
fn long_names_cut_at_a_character() {
    // 60 characters, 120 bytes: cut to 24 characters, never in the middle of one.
    let long = "áéíóúý".repeat(10);
    let s = with_procs(vec![proc(1, &long, 5.0, 0)]);
    let t = tip(&Hit::Core(0), std::iter::once(&s), 1);
    assert_eq!(rows_of(&t), [("áéíóúý".repeat(4).as_str(), "5%", true)]);
}

#[test]
fn no_processes() {
    let s = with_procs(Vec::new());
    let t = tip(&Hit::Core(0), std::iter::once(&s), 1);
    assert!(t.top.is_none());
    assert_eq!(t.lines.last().unwrap().0, "No processes were kept for this moment.");
    // The Wait track lists no processes and adds no note.
    let t = tip(&Hit::Track(Track::Wait), std::iter::once(&s), 1);
    assert!(t.top.is_none());
    assert!(t.lines.iter().all(|l| !l.0.contains("were kept")));
    // When nothing reaches a measured level there is no table, and no "were kept" note either.
    let s = with_procs(vec![proc(1, "asleep", 0.2, 0)]);
    let t = tip(&Hit::Core(0), std::iter::once(&s), 1);
    assert!(t.top.is_none() && t.lines.iter().all(|l| !l.0.contains("were kept")));
    // Gap tick: only the gap line.
    let gap = fake(900).at_seq(900 - 221).unwrap().clone();
    let t = tip(&Hit::Core(0), std::iter::once(&gap), 1);
    assert!(t.top.is_none() && t.lines.len() == 1);
}

#[test]
fn processes_by_track() {
    // Memory: the three largest, mem 0 dropped. At a tie of 300 MiB the smaller pid comes first.
    let mut m = Vec::new();
    for (pid, mib) in [(1, 100u64), (2, 300), (3, 300), (4, 0), (5, 50), (6, 200)] {
        let mut p = proc(pid, &format!("m{pid}"), 0.0, 0);
        p.mem = mib << 20;
        m.push(p);
    }
    let s = with_procs(m);
    let t = tip(&Hit::Track(Track::Mem), std::iter::once(&s), 1);
    assert_eq!(rows_of(&t), [("m2", "300 MiB", false), ("m3", "300 MiB", false), ("m6", "200 MiB", false)]);

    // GPU: the three largest, 0 dropped.
    let mut g = Vec::new();
    for (pid, v) in [(12, 12.0), (40, 40.0), (41, 40.0), (7, 0.0)] {
        let mut p = proc(pid, &format!("g{pid}"), 0.0, 0);
        p.gpu = v;
        g.push(p);
    }
    let s = with_procs(g);
    let t = tip(&Hit::Track(Track::Gpu), std::iter::once(&s), 1);
    assert_eq!(rows_of(&t), [("g40", "40%", false), ("g41", "40%", false), ("g12", "12%", false)]);

    // Disk: io_r + io_w, a process with io_ok=false is dropped even with a large number.
    let mut d1 = proc(1, "d1", 0.0, 0);
    d1.io_r = 2048.0;
    d1.io_ok = true;
    let mut d2 = proc(2, "d2", 0.0, 0);
    d2.io_r = 1_000_000.0;
    let mut d3 = proc(3, "d3", 0.0, 0);
    d3.io_r = 512.0;
    d3.io_w = 512.0;
    d3.io_ok = true;
    let s = with_procs(vec![d1, d2, d3]);
    let t = tip(&Hit::Track(Track::Disk), std::iter::once(&s), 1);
    assert_eq!(rows_of(&t), [("d1", "2.0 KiB/s", false), ("d3", "1.0 KiB/s", false)]);

    // Network: same rule, net_ok=false is dropped.
    let mut n1 = proc(1, "n1", 0.0, 0);
    n1.net_rx = 1024.0;
    n1.net_ok = true;
    let mut n2 = proc(2, "n2", 0.0, 0);
    n2.net_rx = 9e9;
    let s = with_procs(vec![n1, n2]);
    let t = tip(&Hit::Track(Track::Net), std::iter::once(&s), 1);
    assert_eq!(rows_of(&t), [("n1", "1.0 KiB/s", false)]);
}

#[test]
fn group_of_exactly_one_beat() {
    // The headline takes the number of the busiest tick. The table must take that same tick too, not mix them.
    let mut quiet = with_procs(vec![proc(1, "old", 90.0, 3)]);
    quiet.sys.cpu.cores[3].busy = 10.0;
    let mut busy = with_procs(vec![proc(2, "new", 70.0, 3)]);
    busy.sys.cpu.cores[3].busy = 95.0;
    let t = tip(&Hit::Core(3), [&quiet, &busy].into_iter(), 2);
    assert!(t.lines[0].0.contains(", 95%,"), "{}", t.lines[0].0);
    assert_eq!(rows_of(&t), [("new", "70%", true)]);
}

/// A 900 tick history with any number of cores, the first half P and the second half E.
fn with_cores(n: usize) -> History {
    let src = fake(900);
    let mut h = History::new();
    for back in (0..src.len()).rev() {
        let mut s = src.get(back).unwrap().clone();
        let from = s.sys.cpu.cores.clone();
        s.sys.cpu.cores = (0..n)
            .map(|i| {
                let mut c = from[(i * 32 / n + i % 7) % 32].clone();
                c.kind = if i < n / 2 { CoreKind::P } else { CoreKind::E };
                c
            })
            .collect();
        h.push(s);
    }
    h
}

#[test]
fn survives_odd_data() {
    harness([620.0, 828.0], 0.75, History::new());
    for n in [0, 1, 128, 600] {
        let mut h = harness([636.0, 848.0], 0.84, with_cores(n));
        h.hover_at(pos2(200.0, 300.0));
        h.run();
    }
    // No core can be read and the history is short: every shape still has real coordinates.
    let src = fake(3);
    let mut hist = History::new();
    for back in (0..src.len()).rev() {
        let mut s = src.get(back).unwrap().clone();
        s.sys.cpu.cores = Default::default();
        hist.push(s);
    }
    let mut h = harness([636.0, 848.0], 1.0, hist);
    h.hover_at(pos2(200.0, 135.0));
    h.run();
    let all = drawn(&h);
    assert!(all.iter().any(|(_, s)| s.starts_with("Recording since")));
    assert!(all.iter().all(|(r, _)| r.is_finite()), "{all:?}");
    // A window smaller than the column head itself.
    harness([120.0, 60.0], 1.0, fake(30));
}

// seq of the events in `fake(900)`, see `history::tests::events_of_fake`.
fn event_button(h: &Ui, seq: u64) -> Pos2 {
    let s = h.state();
    let e = s.hist.at_seq(seq).unwrap();
    let label = format!("Event at {}: {}", theme::clock(e.wall), e.verdict.line);
    drop(s);
    h.get_by_label(&label).rect().center()
}

#[test]
fn clicking_an_event_jumps_to_its_seq() {
    let mut h = wide(900);
    // Level 4 merges 5 ticks per row: a click that falls through to the strata gives 864, 804... not the exact tick.
    h.state().strata.zoom = 4;
    // The first frame builds the cache, only the next one has the click areas in the accessibility tree.
    h.hover_at(pos2(300.0, 300.0));
    h.run();
    for seq in [861, 801, 741, 677, 601] {
        let at = event_button(&h, seq);
        h.state().sel.cursor = None;
        h.drag_at(at);
        h.run();
        h.drop_at(at);
        h.run();
        assert_eq!(h.state().sel.cursor, Some(seq));
    }
    // Hovering shows the line of that moment, not that of the live snapshot.
    let at = event_button(&h, 741);
    h.state().sel.cursor = None;
    h.hover_at(at);
    h.run_steps(8);
    h.get_by_label("CPU is throttling from heat: 97°C, held back 520 ms every second.");
}

#[test]
fn mark_out_of_the_buffer_is_cleared() {
    // fake(3600) holds seq 1..=3600, one more tick drops seq 1.
    let mut h = wide(3600);
    {
        let s = &mut *h.state();
        (s.sel.a, s.sel.b, s.sel.cursor) = (Some(1), Some(2), Some(1));
    }
    h.run();
    let marks = |h: &Ui| {
        let s = h.state();
        (s.sel.a, s.sel.b, s.sel.cursor)
    };
    assert_eq!(marks(&h), (Some(1), Some(2), Some(1)));
    next(&mut h.state().hist);
    h.run();
    assert_eq!(marks(&h), (None, Some(2), None));
    assert!(!h.state().strata.scrolled(), "a lost cursor returns to the present, not stuck at the bottom");
}

/// All the text being drawn: where it is and what it says.
fn drawn(h: &Ui) -> Vec<(Rect, String)> {
    fn walk(s: &Shape, out: &mut Vec<(Rect, String)>) {
        match s {
            Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
            Shape::Text(t) if !t.galley.job.text.trim().is_empty() => {
                out.push((t.galley.mesh_bounds.translate(t.pos.to_vec2()), t.galley.job.text.clone()));
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    h.output().shapes.iter().for_each(|c| walk(&c.shape, &mut out));
    out
}

/// Every core split, every zoom level, with and without a cursor: text does not overlap or leave its column, and the
/// cursor's time tag covers no core. Widths are those of the real app (windows of 900, 1440, 1900).
#[test]
fn text_neither_overlaps_nor_overflows() {
    for code in ["en", "vi"] {
        assert!(crate::i18n::set(code));
        for w in [379.0, 619.0, 759.0] {
            for (p, e) in [(1, 4), (2, 8), (4, 8), (8, 16), (64, 64), (8, 0)] {
                let mut hist = with_cores(p + e);
                let mut s = hist.live().unwrap().clone();
                s.seq += 1;
                for (i, c) in s.sys.cpu.cores.iter_mut().enumerate() {
                    c.kind = if i < p { CoreKind::P } else { CoreKind::E };
                    c.busy = 100.0;
                }
                hist.push(s);
                let mut h = harness([w + 16.0, 2000.0], 1.0, hist);
                for (zoom, cursor) in (0..ZOOMS.len()).flat_map(|z| [(z, None), (z, Some(850))]) {
                    {
                        let s = &mut *h.state();
                        (s.strata.zoom, s.strata.chosen, s.sel.cursor) = (zoom, true, cursor);
                    }
                    h.run();
                    let at = format!("{code}, width {w}, {p}+{e} cores, level {zoom}, cursor {cursor:?}");
                    let all = drawn(&h);
                    for (i, (r, s)) in all.iter().enumerate() {
                        assert!(r.left() >= 7.5 && r.right() <= 8.5 + w, "{at}: {s:?} goes outside {r:?}");
                        for (other, t) in &all[i + 1..] {
                            let both = r.intersect(*other);
                            assert!(both.width() < 0.75 || both.height() < 0.75, "{at}: {s:?} overlaps {t:?}");
                        }
                    }
                    let kinds: Vec<CoreKind> =
                        h.state().hist.live().unwrap().sys.cpu.cores.iter().map(|c| c.kind).collect();
                    let plan = Plan::new(Rect::from_min_size(pos2(8.0, 8.0), vec2(w, 1984.0)), &kinds, 1.0);
                    let clocks = all.iter().filter(|(r, s)| s.contains(':') && s.len() <= 8 && r.top() > GROUND);
                    for (r, s) in clocks {
                        assert!(r.right() < plan.cores().min, "{at}: {s:?} covers cores, {r:?}");
                    }
                }
            }
        }
    }
}

/// A lower window that hides the cursor scrolls to it; if the user scrolled away from the cursor, it is left alone.
#[test]
fn cursor_stays_visible_after_a_height_change() {
    let mut h = wide(900);
    h.state().sel.cursor = Some(650);
    h.run();
    let seen = |h: &Ui, room: u64| {
        let s = h.state();
        s.strata.view((1, 900)).row_of(650).is_some_and(|r| r * 2 < room)
    };
    assert!(seen(&h, 712));
    h.set_size(vec2(636.0, 448.0));
    h.run();
    assert!(seen(&h, 312), "the window got lower and the cursor is hidden");
    scroll(&mut h, 400.0);
    h.run();
    assert!(!seen(&h, 312), "scrolling away must not be pulled back");
}

#[test]
fn snap_strata_event_marks() {
    event_marks("snap_strata_event_marks");
}

#[test]
fn snap_dark_strata() {
    theme::set_dark(true);
    event_marks("snap_dark_strata");
}

fn event_marks(name: &str) {
    let mut h = wide(900);
    {
        let s = &mut *h.state();
        // A in the middle of the throttling stretch, the cursor on an event, B in the low RAM stretch.
        (s.sel.a, s.sel.b, s.sel.cursor) = (Some(770), Some(880), Some(801));
    }
    h.hover_at(pos2(300.0, 300.0));
    h.run();
    let at = event_button(&h, 741);
    h.hover_at(at);
    h.run_steps(8);
    h.snapshot(name);
}

/// `fake(900)` where each card with an index in `asleep` sleeps for the last 300 ticks, like the collector: no numbers.
fn sleeping(cards: usize, asleep: &[usize]) -> History {
    let full = fake(900);
    let mut hist = History::new();
    for i in (0..full.len()).rev() {
        let mut s = full.get(i).unwrap().clone();
        s.sys.gpus.truncate(cards);
        for (c, g) in s.sys.gpus.iter_mut().enumerate() {
            if i < 300 && asleep.contains(&c) {
                *g = crate::model::Gpu {
                    name: g.name.clone(),
                    mem_total: g.mem_total,
                    asleep: true,
                    ..Default::default()
                };
            }
        }
        hist.push(s);
    }
    hist
}

#[test]
fn sleeping_card_is_not_shown_as_zero_percent() {
    let line = |hist: &History| tip(&Hit::Track(Track::Gpu), hist.get(0).into_iter(), 1).lines[0].0.clone();
    // Discrete card asleep, Intel card awake: the number is the awake card's, the tooltip says which one sleeps.
    let hist = sleeping(2, &[0]);
    let s = hist.get(0).unwrap();
    assert_eq!(gpu(s), Some(s.sys.gpus[1].util));
    let want = format!("NVIDIA RTX A3500 asleep, Intel UHD Graphics {:.0}%", s.sys.gpus[1].util);
    assert!(line(&hist).ends_with(&want), "{}", line(&hist));
    // Every card asleep, or the only card of the machine asleep: no number.
    for hist in [sleeping(2, &[0, 1]), sleeping(1, &[0])] {
        assert_eq!(gpu(hist.get(0).unwrap()), None);
        assert!(!line(&hist).contains('%'), "{}", line(&hist));
    }
    // A group of several ticks with one awake: the tooltip takes that one, even though it is older and at 0%.
    let asleep = sleeping(1, &[0]);
    let mut awake = asleep.get(0).unwrap().clone();
    awake.sys.gpus[0].asleep = false;
    let group = [asleep.get(0).unwrap(), &awake];
    assert!(tip(&Hit::Track(Track::Gpu), group.into_iter(), 2).lines[0].0.ends_with("A3500 0%"));
}

#[test]
fn snap_strata_gpu_asleep() {
    // Discrete card asleep, Intel card awake, mouse on the GPU track.
    let h = harness([620.0, 828.0], 1.0, sleeping(2, &[0]));
    h.hover_at(pos2(568.0, GROUND + 261.0));
    snap(h, "snap_strata_gpu_asleep");
}

#[test]
fn snap_strata_gpu_both_asleep() {
    snap(harness([620.0, 828.0], 1.0, sleeping(2, &[0, 1])), "snap_strata_gpu_both_asleep");
}

#[test]
fn snap_strata_gpu_asleep_vi() {
    assert!(crate::i18n::set("vi"));
    snap(harness([620.0, 828.0], 1.0, sleeping(1, &[0])), "snap_strata_gpu_asleep_vi");
}

fn snap(mut h: Ui, name: &str) {
    h.run();
    h.snapshot(name);
}

#[test]
fn snap_strata() {
    snap(wide(900), "snap_strata");
}

#[test]
fn snap_strata_084() {
    snap(harness([636.0, 848.0], 0.84, fake(900)), "snap_strata_084");
}

#[test]
fn snap_strata_cursor() {
    let h = wide(900);
    h.state().sel.cursor = Some(770);
    snap(h, "snap_strata_cursor");
}

#[test]
fn snap_strata_hover() {
    let h = wide(900);
    h.hover_at(pos2(64.0 + 7.0 * 10.0 + 4.0, GROUND + 261.0));
    snap(h, "snap_strata_hover");
}

#[test]
fn snap_strata_hover_track() {
    // Middle of the Disk column.
    let h = wide(900);
    h.hover_at(pos2(508.0, GROUND + 261.0));
    snap(h, "snap_strata_hover_track");
}

#[test]
fn snap_strata_hover_corner() {
    // Close to the bottom right corner of the window: the tooltip must flip up and not overflow.
    let h = wide(900);
    h.hover_at(pos2(610.0, GROUND + 706.0));
    snap(h, "snap_strata_hover_corner");
}

#[test]
fn snap_strata_narrow() {
    snap(harness([380.0, 700.0], 1.0, fake(900)), "snap_strata_narrow");
}

#[test]
fn snap_strata_fresh() {
    snap(wide(20), "snap_strata_fresh");
}

#[test]
fn snap_strata_4_cores() {
    snap(harness([636.0, 848.0], 1.0, with_cores(4)), "snap_strata_4_cores");
}

/// `cargo test --release bench_draw -- --ignored --nocapture`. Only measures `show`, not tessellation or texture
/// upload.
#[test]
#[ignore = "timing measurement"]
fn bench_draw() {
    let ctx = egui::Context::default();
    theme::install(&ctx);
    let (mut strata, mut sel, mut hist) = (Strata::default(), Sel::default(), fake(3600));
    for zoom in [DEFAULT_ZOOM, 5] {
        (strata.zoom, strata.chosen) = (zoom, true);
        for rebuild in [false, true] {
            let mut total = std::time::Duration::ZERO;
            for frame in 0..201 {
                if rebuild {
                    next(&mut hist);
                }
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(620.0, 828.0))),
                    ..Default::default()
                };
                ctx.run_ui(input, |ui| {
                    let at = std::time::Instant::now();
                    strata.show(ui, &hist, &mut sel);
                    // The first frame rebuilds, so skip it.
                    if frame > 0 {
                        total += at.elapsed();
                    }
                })
                .drop_without_applying_deltas();
            }
            println!("level {zoom}, rebuild {rebuild}: {:?} per frame", total / 200);
        }
    }
}

// ---- Settling beat ----

/// Sets the clock, then draws exactly one frame.
fn frame(h: &mut Ui, at: f64) {
    h.input_mut().time = Some(at);
    h.step();
}

/// Strata with motion and one beat that just arrived at `T0`. New numbers differ a lot from the old ones so the wave
/// shows: even and odd cores swap busy and idle, cores 8..12 are throttled.
const T0: f64 = 10.0;

fn beating(motion: bool) -> Ui {
    let mut h = wide(900);
    h.input_mut().focused = true;
    h.state().strata.motion = motion;
    frame(&mut h, 1.0);
    {
        let s = &mut *h.state();
        let mut new = s.hist.live().unwrap().clone();
        new.seq += 1;
        new.wall += 1;
        for (i, c) in new.sys.cpu.cores.iter_mut().enumerate() {
            c.busy = [96.0, 62.0, 38.0, 80.0, 24.0, 100.0, 50.0, 70.0][(i * 3) % 8];
            c.throttled = (8..12).contains(&i);
        }
        s.hist.push(new);
    }
    frame(&mut h, T0);
    h
}

fn at(motion: bool, ms: u32) -> Ui {
    let mut h = beating(motion);
    frame(&mut h, T0 + f64::from(ms) / 1000.0);
    h
}

#[test]
fn snap_beat_080ms() {
    at(true, 80).snapshot("snap_beat_080ms");
}

#[test]
fn snap_beat_200ms() {
    at(true, 200).snapshot("snap_beat_200ms");
}

#[test]
fn snap_beat_300ms() {
    at(true, 300).snapshot("snap_beat_300ms");
}

#[test]
fn tracks_show_no_gap_while_sliding() {
    // Start of the settling phase: the strata are still almost a whole row off their final place.
    let mut h = at(true, 245);
    let img = h.render().unwrap();
    let rect = Rect::from_min_max(pos2(8.0, 8.0), pos2(612.0, 820.0));
    let kinds: Vec<CoreKind> = fake(900).live().unwrap().sys.cpu.cores.iter().map(|c| c.kind).collect();
    let plan = Plan::new(rect, &kinds, 1.0);
    let paper = [theme::panel().r(), theme::panel().g(), theme::panel().b(), 255];
    for &(track, x, w) in &plan.tracks {
        let inked = (x as u32 + 1..(x + w) as u32 - 1).any(|px| img.get_pixel(px, 819).0 != paper);
        assert!(inked, "bottom of track {} is only background", track.name());
    }
}

#[test]
fn end_of_beat_equals_no_motion() {
    let still = at(false, 400).render().unwrap();
    assert!(at(true, 400).render().unwrap() == still);
    assert!(at(true, 200).render().unwrap() != still);
    // Losing focus mid beat: draw the final state directly.
    let mut h = beating(true);
    h.input_mut().focused = false;
    frame(&mut h, T0 + 0.2);
    assert!(h.render().unwrap() == still);
    // Regaining focus within the same beat does not resume it either.
    h.input_mut().focused = true;
    frame(&mut h, T0 + 0.25);
    assert!(h.render().unwrap() == still);
}

/// Number of frames one beat asks for, the first included: follows the app's repaint requests until it
/// stops asking for a short one.
fn frames(h: &mut Ui, mut now: f64) -> u32 {
    let mut n = 1;
    loop {
        let delay = h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        if delay > std::time::Duration::from_millis(100) || n > 100 {
            return n;
        }
        now += delay.as_secs_f64();
        frame(h, now);
        n += 1;
    }
}

#[test]
fn one_beat_takes_at_most_14_frames() {
    let mut h = beating(true);
    let n = frames(&mut h, T0);
    assert!((12..=14).contains(&n), "{n} frames");
    assert_eq!(h.state().strata.builds, 2, "textures must not be rebuilt during a beat");

    let mut h = beating(false);
    assert_eq!(frames(&mut h, T0), 1);

    let mut h = beating(true);
    h.input_mut().focused = false;
    next(&mut h.state().hist);
    frame(&mut h, T0 + 1.0);
    assert_eq!(frames(&mut h, T0 + 1.0), 1, "without focus, one frame per snapshot");
}

#[test]
fn rewind_scroll_gap_or_seq_jump_stops_motion() {
    let run = |edit: &dyn Fn(&mut State)| {
        let mut h = beating(true);
        frame(&mut h, T0 + 0.5);
        edit(&mut h.state());
        frame(&mut h, T0 + 1.0);
        frames(&mut h, T0 + 1.0)
    };
    let push = |s: &mut State, skip: u64, gap: bool| {
        let mut new = s.hist.live().unwrap().clone();
        new.seq += skip;
        new.wall += 1;
        new.gap = gap;
        s.hist.push(new);
    };
    assert!(run(&|s| push(s, 1, false)) > 10);
    assert_eq!(run(&|s| push(s, 2, false)), 1, "just shown again: no catching up");
    assert_eq!(run(&|s| push(s, 1, true)), 1);
    assert_eq!(
        run(&|s| {
            push(s, 1, true);
            push(s, 1, false);
        }),
        1
    );
    assert_eq!(
        run(&|s| {
            s.sel.cursor = Some(500);
            push(s, 1, false);
        }),
        1
    );
    assert_eq!(
        run(&|s| {
            s.strata.top = Some(500);
            push(s, 1, false);
        }),
        1
    );
}

#[test]
fn slides_only_when_a_row_arrives() {
    assert_eq!(slide(Some(900), 901, 1, -1.6), -2.0);
    // Merged by 2: 900 and 901 share row 450, 902 opens a new row.
    assert_eq!(slide(Some(900), 901, 2, -2.0), 0.0);
    assert_eq!(slide(Some(901), 902, 2, -2.0), -2.0);
    assert_eq!(slide(None, 1, 1, -2.0), 0.0);
}

/// Opens the app as it really happens: the first frame has no data yet, the data arrives at `T0`.
fn opening(motion: bool) -> Ui {
    let mut h = harness([620.0, 828.0], 1.0, History::new());
    h.state().strata.motion = motion;
    h.state().hist = fake(900);
    frame(&mut h, T0);
    h
}

#[test]
fn snap_opening_350ms() {
    let mut h = opening(true);
    frame(&mut h, T0 + 0.35);
    h.snapshot("snap_opening_350ms");
}

#[test]
fn opening_reveal_runs_once() {
    let still = opening(false).render().unwrap();
    let mut h = opening(true);
    assert!(h.render().unwrap() != still);
    let n = frames(&mut h, T0);
    assert!((22..=24).contains(&n), "{n} frames");
    assert!(h.render().unwrap() == still, "after 700 ms it is identical to the still image");
    // Data that goes away and comes back does not get revealed again.
    h.state().hist = History::new();
    frame(&mut h, T0 + 5.0);
    h.state().hist = fake(900);
    frame(&mut h, T0 + 6.0);
    assert_eq!(frames(&mut h, T0 + 6.0), 1);

    // Opened without focus: drawn directly, and gaining focus later does not reveal either.
    let mut h = harness([620.0, 828.0], 1.0, History::new());
    h.state().strata.motion = true;
    h.input_mut().focused = false;
    h.state().hist = fake(900);
    frame(&mut h, T0);
    assert!(h.render().unwrap() == still);
    h.input_mut().focused = true;
    frame(&mut h, T0 + 0.1);
    assert!(h.render().unwrap() == still);
}
