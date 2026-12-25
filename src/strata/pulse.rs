//! Settling beat (section 7.6). Every shape is a pure function of `t` (ms since the snapshot appeared in the UI), the
//! number of cores and the grain index: no state, no randomness.
//!
//! Three overlapping phases: a wave sweeps across the columns and makes the caps hop (0..160); the column bodies
//! fade, grains pour from the top down to the ground (100..340) and settle into a slab; then the strata slide down
//! one row and the slab sinks into them (240..400).

use super::*;
use crate::model::Core;

pub(super) const BEAT_MS: f32 = 400.0;
/// The strata are revealed gradually on app start, once.
pub(super) const REVEAL_MS: f32 = 700.0;
const MAX_GRAINS: usize = 192;
const GRAINS_PER_CORE: f32 = 6.0;
const GRAIN: f32 = 2.0;
/// Thickness of the sediment slab once all grains have settled.
const SLAB_H: f32 = 8.0;
/// How high a cap hops at most as the wave crest passes: a full column (48) plus the cap (2) still fits the 56 surface
/// strip.
pub(super) const HOP: f32 = 6.0;

pub(super) fn ease_out(x: f32) -> f32 {
    1.0 - (1.0 - unit(x)).powi(3)
}

/// The elapsed part, 0..1, of the span of length `len` that starts at `from`.
fn frac(t: f32, from: f32, len: f32) -> f32 {
    unit((t - from) / len)
}

/// How long until the wave reaches column `i`: 4 ms per core. Above 32 cores it is squeezed so the last one still
/// makes it before 160 ms.
fn delay(i: usize, n: usize) -> f32 {
    (i as f32 * (124.0 / n.saturating_sub(1).max(1) as f32).min(4.0)).min(124.0)
}

fn smooth(x: f32) -> f32 {
    x * x * (3.0 - 2.0 * x)
}

/// Settle level 0..1: how much of one row the strata have slid.
pub(super) fn settle(t: f32) -> f32 {
    smooth(frac(t, 240.0, 160.0))
}

/// The part of the strata revealed, 0..1, `t` ms after opening.
pub(super) fn revealed(t: f32) -> f32 {
    smooth(frac(t, 0.0, REVEAL_MS))
}

/// The beat phase of one frame: which column is at which value, and how bright the wave crest still is.
pub(super) struct Pulse<'a> {
    pub t: f32,
    pub old: &'a Snapshot,
}

impl Pulse<'_> {
    /// Fade 0..1 of the body of core column `i`: a column that is pouring grains fades so the grains show.
    pub fn pour(&self, i: usize, n: usize, busy: f32) -> f32 {
        if count(busy) == 0 {
            return 0.0;
        }
        frac(self.t, 80.0 + delay(i, n) / 2.0, 50.0) - frac(self.t, 320.0, 70.0)
    }

    /// Column `i` of `n` cores (tracks come after, `i >= n`): the value being drawn and the cap hop 0..1.
    pub fn bar(&self, i: usize, n: usize, old: f32, new: f32) -> (f32, f32) {
        let t = self.t - delay(i, n);
        let v = old + (new - old) * ease_out(t / 36.0);
        let x = frac(t, 0.0, 110.0);
        // Parabola: exactly 0 at both ends.
        let crest = 4.0 * x * (1.0 - x);
        (v, crest)
    }
}

fn count(busy: f32) -> usize {
    (unit(busy / 100.0) * GRAINS_PER_CORE).round() as usize
}

/// When grain `j` of core `i` leaves the top of the column and when it hits the ground.
fn flight(i: usize, n: usize, j: usize) -> (f32, f32) {
    // Later cores release later, so the grain rain also leans with the direction of the wave.
    let start = 100.0 + delay(i, n) * 0.75 + j as f32 * 20.0;
    (start, (start + 120.0).min(340.0))
}

/// The grains in flight. The cap of 192 counts grains released, not grains in flight, so grains do not flicker.
pub(super) fn grains(t: f32, plan: &Plan, cores: &[Core]) -> Vec<(Rect, Color32)> {
    let ground = plan.body_top();
    let base = ground - 2.0 * plan.px();
    let n = cores.len();
    let mut out = Vec::new();
    let mut dropped = 0;
    for g in &plan.groups {
        for i in 0..g.n {
            let core = g.first + i;
            let Some(c) = cores.get(core) else { break };
            let ink = theme::ramp(c.busy / 100.0);
            let from = base - unit(c.busy / 100.0) * BAR_H - 2.0;
            for j in 0..count(c.busy).min(MAX_GRAINS - dropped) {
                dropped += 1;
                let (start, end) = flight(core, n, j);
                if t < start || t >= end {
                    continue;
                }
                let x = frac(t, start, end - start);
                // The faster it falls the longer a grain gets, so the eye can read the direction of the fall.
                let long = GRAIN + 4.0 * x;
                let y = from + (ground - long - from) * x * x;
                // Each grain has its own lane in the cell, offset by core so they do not form straight rows.
                let lane = ((j * 5 + core * 3) % 10) as f32 / 9.0;
                let x = g.x + i as f32 * plan.pitch + lane * (plan.cell - GRAIN).max(0.0);
                out.push((Rect::from_min_size(pos2(x, y), vec2(GRAIN, long)), ink));
            }
        }
    }
    out
}

/// The sediment slabs on the ground, the new layer taking shape: thickening from the first core to the last, then
/// sinking entirely into the strata. Idle cores get a part too, since the new layer has every core.
pub(super) fn slabs(t: f32, plan: &Plan, cores: &[Core]) -> Vec<(Rect, Color32)> {
    let ground = plan.body_top();
    let n = cores.len();
    let mut out = Vec::new();
    for g in &plan.groups {
        for i in 0..g.n {
            let core = g.first + i;
            let Some(c) = cores.get(core) else { break };
            let h = SLAB_H * frac(t, 110.0 + delay(core, n) * 0.75, 140.0) * (1.0 - settle(t));
            if h > 0.0 {
                let x = g.x + i as f32 * plan.pitch;
                let rect = Rect::from_min_max(pos2(x, ground - h), pos2(x + plan.pitch, ground));
                out.push((rect, theme::ramp(c.busy / 100.0)));
            }
        }
    }
    out
}

/// Grains and slabs are drawn over the surface strip.
pub(super) fn draw(p: &Painter, t: f32, plan: &Plan, cores: &[Core]) {
    for (rect, ink) in slabs(t, plan, cores) {
        p.rect_filled(rect.expand2(vec2(0.0, plan.px())).with_max_y(rect.top()), 0.0, canvas());
        p.rect_filled(rect, 0.0, ink);
    }
    for (rect, ink) in grains(t, plan, cores) {
        p.rect_filled(rect, 0.0, ink);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(n: usize) -> Plan {
        let rect = Rect::from_min_max(pos2(0.0, 0.0), pos2(604.0, 800.0));
        Plan::new(rect, &vec![CoreKind::Plain; n], 1.0)
    }

    fn cores(n: usize, busy: f32) -> Vec<Core> {
        vec![Core { busy, ..Core::default() }; n]
    }

    #[test]
    fn wave_sweeps_from_first_core_to_last() {
        let old = Snapshot::default();
        let bar = |t, i| Pulse { t, old: &old }.bar(i, 32, 0.0, 80.0);
        // Core i lags 4i ms and changes over 36 ms, cubic ease-out: halfway is 1 - 0.5³ = 0.875.
        assert_eq!(bar(0.0, 0), (0.0, 0.0));
        assert_eq!(bar(55.0, 0).1, 1.0, "the cap hops highest in the middle of 110 ms");
        assert_eq!(bar(18.0, 0).0, 70.0);
        assert_eq!(bar(18.0, 10), (0.0, 0.0), "the wave has not arrived");
        assert_eq!(bar(58.0, 10).0, 70.0);
        assert_eq!(bar(160.0, 31).0, 80.0);
        assert_eq!(bar(234.0, 31), (80.0, 0.0), "the cap comes to rest before the beat ends");
        assert!(bar(200.0, 31).1 > 0.5, "at 200 ms the wave is still at the right edge");
        // 128 cores: still makes it in 160 ms.
        assert_eq!(Pulse { t: 160.0, old: &old }.bar(127, 128, 0.0, 80.0).0, 80.0);
    }

    #[test]
    fn grain_count_follows_load_capped_at_192() {
        // round(busy × 6 / 100): no grain at 8%, one at 9%, six at 100%.
        assert_eq!([0.0, 8.0, 9.0, 50.0, 100.0, f32::NAN].map(count), [0, 0, 1, 3, 6, 0]);
        // All grains of 32 fully loaded cores lie within 100..340.
        let (p, c) = (plan(32), cores(32, 100.0));
        for i in 0..32 {
            for j in 0..6 {
                let (a, b) = flight(i, 32, j);
                assert!(a >= 100.0 && b <= 340.0 && b > a, "core {i} grain {j}: {a}..{b}");
            }
        }
        assert!(grains(99.0, &p, &c).is_empty() && grains(340.0, &p, &c).is_empty());
        // At 200 ms: grain j of core i starts at 100 + 3i + 20j, so it can be in flight when 3i + 20j <= 100.
        let want: usize = (0..32).map(|i| (0..6).filter(|j| 3 * i + 20 * j <= 100).count()).sum();
        assert_eq!(grains(200.0, &p, &c).len(), want);
        // 64 fully loaded cores want to release 384 grains: only the first 32 cores release.
        let (p, c) = (plan(64), cores(64, 100.0));
        let most = (100..340).map(|t| grains(t as f32, &p, &c).len()).max().unwrap();
        assert!(most <= 192);
        let right = p.groups[0].x + 32.0 * p.pitch;
        assert!((100..340).all(|t| grains(t as f32, &p, &c).iter().all(|g| g.0.min.x < right)));
    }

    #[test]
    fn grains_fall_from_column_top_to_ground() {
        let (p, c) = (plan(2), cores(2, 100.0));
        let ground = p.body_top();
        // Top of a full column: base - 48, plus 2 px of cap. Core 0's first grain leaves at 100 ms and lands at 220.
        let grain = |t| grains(t, &p, &c)[0].0;
        assert_eq!((grain(100.0).min.y, grain(100.0).height()), (ground - 2.0 - 48.0 - 2.0, 2.0));
        // Half the time covers only a quarter of the way (ease-in), the grain is 2 + 4/2 long.
        let from = grain(100.0).min.y;
        assert_eq!((grain(160.0).min.y, grain(160.0).height()), (from + (ground - 4.0 - from) * 0.25, 4.0));
        // Grains carry the core's load color. Light throttling is common on laptops,
        // recoloring every second is a false alarm.
        assert!(grains(230.0, &p, &c).iter().all(|g| g.1 == theme::ramp(1.0)));
    }

    #[test]
    fn slab_tilts_with_the_wave() {
        let (p, c) = (plan(32), cores(32, 0.0));
        let h: Vec<f32> = slabs(200.0, &p, &c).iter().map(|s| s.0.height()).collect();
        assert!(h.len() > 20 && h.windows(2).all(|w| w[1] < w[0]));
    }

    #[test]
    fn slab_thickens_then_sinks() {
        let (p, c) = (plan(1), cores(1, 100.0));
        let h = |t| slabs(t, &p, &c).first().map_or(0.0, |s| s.0.height());
        assert_eq!(h(110.0), 0.0);
        assert_eq!(h(180.0), 4.0, "halfway through 110..250");
        // At 320 it is already full, and the settling beat is halfway.
        assert_eq!((h(320.0), h(400.0)), (4.0, 0.0));
        // Column bodies fade while pouring and are solid again before the beat ends; a core with no grains
        // does not fade.
        let old = Snapshot::default();
        let pour = |t, busy| Pulse { t, old: &old }.pour(0, 1, busy);
        assert_eq!([0.0, 200.0, 390.0].map(|t| pour(t, 100.0)), [0.0, 1.0, 0.0]);
        assert_eq!(pour(200.0, 8.0), 0.0);
    }
}
