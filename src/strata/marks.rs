//! Comparison marks A and B and the event markers in the time column (section 7.4).

use super::*;
use eframe::egui::{Id, Ui};

/// Side of a mark's tag.
const TAG: f32 = 12.0;
/// Of two events closer than this (points), only one is kept.
const APART: f32 = 10.0;

pub(super) struct Event {
    pub y: f32,
    pub seq: u64,
    pub level: Level,
}

fn weight(level: Level) -> u8 {
    match level {
        Level::Ok => 0,
        Level::Note => 1,
        Level::Warn => 2,
        Level::Crit => 3,
    }
}

/// Drops crowded events: the heavier one is kept, at equal weight the newer one.
fn thin(mut all: Vec<Event>) -> Vec<Event> {
    all.sort_by_key(|e| std::cmp::Reverse((weight(e.level), e.seq)));
    let mut kept: Vec<Event> = Vec::new();
    for e in all {
        if kept.iter().all(|k| (k.y - e.y).abs() >= APART) {
            kept.push(e);
        }
    }
    kept
}

/// Middle of the row holding `seq`, in points; outside the view it falls outside the body's range.
fn row_mid(plan: &Plan, view: View, seq: u64) -> f32 {
    let row = view.g0 as i64 - (seq / view.per) as i64;
    let y = plan.body_top() + (row as f32 + 0.5) * view.px as f32 / plan.ppp;
    (y * plan.ppp).round() / plan.ppp
}

/// The events that lie entirely inside the view.
pub(super) fn events(hist: &History, plan: &Plan, view: View) -> Vec<Event> {
    let (top, bottom) = (plan.body_top() + APART / 2.0, plan.rect.bottom() - APART / 2.0);
    let all = hist.events().into_iter().map(|(seq, level, _)| Event { y: row_mid(plan, view, seq), seq, level });
    thin(all.filter(|e| e.y >= top && e.y <= bottom).collect())
}

/// The tick mark at the right edge of the time column; event markers sit right there so they never touch labels.
pub(super) fn tick_x(plan: &Plan) -> f32 {
    plan.rect.left() + if plan.wide { 50.0 } else { 40.0 }
}

/// Draws the event markers and takes hover and clicks. Call after the body's click area so the markers are on top.
pub(super) fn show_events(
    ui: &mut Ui,
    p: &Painter,
    plan: &Plan,
    hist: &History,
    list: &[Event],
    sel: &mut Sel,
    dy: f32,
) {
    for e in list {
        let Some(s) = hist.at_seq(e.seq) else { continue };
        let c = pos2(tick_x(plan) + 1.5, e.y + dy);
        // Swallow drags too: otherwise the history area below gets the press and sets the cursor by row.
        let res = ui.interact(
            Rect::from_center_size(c, Vec2::splat(APART)),
            Id::unique(("mach-event", e.seq)),
            Sense::click_and_drag(),
        );
        let (time, line) = (theme::clock(s.wall), s.verdict.line.to_string());
        res.widget_info(|| {
            let label = trf("Event at {time}: {line}", &[("time", &time), ("line", &line)]);
            WidgetInfo::labeled(Role::Button, true, label)
        });
        let ink = if e.level == Level::Crit { danger() } else { primary() };
        // The solid dot of Ok is much smaller than the other shapes; at the same size it looks like a smudge.
        let k = if e.level == Level::Ok { 0.65 } else { 0.5 };
        crate::ui::shape(p, c, e.level, ink, if res.hovered() { k + 0.15 } else { k });
        if res.clicked() && sel.cursor != Some(e.seq) {
            sel.cursor = Some(e.seq);
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(1));
        }
        if res.hovered() {
            Tooltip::for_widget(&res).at_pointer().gap(14.0).width(360.0).show(|ui| {
                ui.label(theme::rich(time, Face::Num, 11.0, muted()));
                ui.label(theme::rich(line, Face::Text, 13.0, primary()));
            });
        }
    }
}

/// The lines of marks A and B (primary with a canvas border), the tags in the time column and the line joining them.
/// `cursor`: where the cursor's time tag is, so the tags stay clear of it. `dy`: slide of the settling beat.
/// Returns the tag centers so the time labels can make room.
pub(super) fn draw(
    p: &Painter,
    plan: &Plan,
    view: View,
    sel: &Sel,
    cursor: Option<f32>,
    labels: &[f32],
    dy: f32,
) -> Vec<f32> {
    let px = plan.px();
    let (top, bottom) = (plan.body_top(), plan.rect.bottom());
    let left = plan.rect.left();
    let marks: Vec<(&str, f32)> = [("A", sel.a), ("B", sel.b)]
        .into_iter()
        .filter_map(|(name, seq)| Some((name, row_mid(plan, view, seq?) + dy)))
        .collect();

    // Tags: avoid the cursor's time tag, then avoid each other.
    let mut tags: Vec<(&str, f32, f32)> = marks.iter().map(|&(name, y)| (name, y, y)).collect();
    for t in &mut tags {
        if let Some(c) = cursor
            && (t.2 - c).abs() < TAG + 2.0
        {
            t.2 = if t.1 > c || c - TAG - 2.0 < top { c + TAG + 2.0 } else { c - TAG - 2.0 };
        }
    }
    if let [a, b] = tags.as_mut_slice()
        && (a.2 - b.2).abs() < TAG + 1.0
    {
        // The older mark (lower on screen) moves down; on the same row it is B.
        let (upper, lower) = if a.1 > b.1 { (b, a) } else { (a, b) };
        lower.2 = upper.2 + TAG + 1.0;
    }

    for &(_, y) in &marks {
        if y < top || y >= bottom {
            continue;
        }
        // The line crosses the time column, unless it would strike through a time label.
        let clash = labels.iter().any(|l| (l - y).abs() < 8.0);
        let from = if clash { plan.groups.first().map_or(left, |g| g.x - px) } else { left + TAG };
        let line = Rect::from_min_max(pos2(from, y - 1.5 * px), pos2(plan.right, y + 1.5 * px));
        p.rect_filled(line, 0.0, canvas());
        p.rect_filled(line.shrink2(vec2(0.0, px)), 0.0, primary());
    }

    let x = left + TAG / 2.0 + px;
    if let [a, b] = tags.as_slice() {
        let (y0, y1) = (a.2.min(b.2) + TAG / 2.0, a.2.max(b.2) - TAG / 2.0);
        let (y0, y1) = (y0.clamp(top, bottom), y1.clamp(top, bottom));
        if y1 > y0 {
            p.vline(x, y0..=y1, Stroke::new(px.max(1.0), primary()));
        }
    }

    let mut shown = Vec::new();
    for &(name, _, at) in &tags {
        if at < top || at > bottom - TAG / 2.0 {
            continue;
        }
        let tag = Rect::from_center_size(pos2(x, at), Vec2::splat(TAG));
        p.rect_filled(tag.expand(px), 2.0, canvas());
        p.rect_filled(tag, 2.0, primary());
        text(p, tag.center(), Align2::CENTER_CENTER, name, Face::NumStrong, 11.0, canvas());
        shown.push(at);
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crowded_events_keep_the_heavier_one() {
        let ev = |y, seq, level| Event { y, seq, level };
        let kept = |v: Vec<Event>| {
            let mut s: Vec<u64> = thin(v).iter().map(|e| e.seq).collect();
            s.sort_unstable();
            s
        };
        // 9 points apart is crowded: an old Crit beats a new Warn. Exactly 10 apart keeps both.
        assert_eq!(kept(vec![ev(100.0, 1, Level::Crit), ev(91.0, 2, Level::Warn)]), [1]);
        assert_eq!(kept(vec![ev(100.0, 1, Level::Crit), ev(90.0, 2, Level::Warn)]), [1, 2]);
        // At the same level, the newer one.
        assert_eq!(kept(vec![ev(100.0, 1, Level::Warn), ev(95.0, 2, Level::Warn)]), [2]);
        // A chain: 100 and 112 do not crowd each other though 106 crowds both; 106 is the lightest so it is dropped.
        let chain = vec![ev(100.0, 1, Level::Note), ev(106.0, 2, Level::Ok), ev(112.0, 3, Level::Note)];
        assert_eq!(kept(chain), [1, 3]);
    }
}
