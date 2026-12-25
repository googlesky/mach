//! Palette, type and number formatting. Contract: docs/PLAN.md sections 3.2, 7.2, 7.3.

use crate::i18n::{lang, trf};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, LazyLock};

use eframe::egui::epaint::text::VariationCoords;
use eframe::egui::style::WidgetVisuals;
use eframe::egui::text::{LayoutJob, TextFormat};
use eframe::egui::{
    Color32, FontData, FontDefinitions, FontFamily, FontId, RichText, Shadow, Stroke, Style, TextStyle, Theme,
};
use eframe::egui::{CornerRadius, Visuals};

/// One set of colours. They are named after their job, not after light or dark (section 7.2).
struct Ink {
    canvas: Color32,  // background
    panel: Color32,   // secondary background
    rule: Color32,    // drawn lines
    muted: Color32,   // secondary text
    primary: Color32, // main text
    accent: Color32,  // ink for data
    danger: Color32,  // critical
    caution: Color32, // warning, only for filled areas
    /// The colour of each resource, in the order of `Res`.
    res: [Color32; 5],
    ramp: [Color32; 9],
}

/// A resource with a colour of its own. The colour follows the resource everywhere: history column, table column,
/// details pane, Machine tab. This order is the order of the history columns, and it is the order that passed the
/// colour blindness check: two neighbouring colours can always be told apart.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Res {
    Cpu,
    Mem,
    Gpu,
    Disk,
    Net,
}

const fn hex(c: u32) -> Color32 {
    Color32::from_rgb((c >> 16) as u8, (c >> 8) as u8, c as u8)
}

const LIGHT: Ink = Ink {
    canvas: hex(0xECEDE7),
    panel: hex(0xDFE1D9),
    rule: hex(0xB4B8AD),
    muted: hex(0x555A52),
    primary: hex(0x1C1B1A),
    accent: hex(0x1F3F6E),
    danger: hex(0xB32A18),
    caution: hex(0xE2B32A),
    res: [hex(0x065DA0), hex(0x45802E), hex(0xAB437B), hex(0x573FA3), hex(0x158E77)],
    ramp: [
        hex(0xDFE8ED),
        hex(0xB6D2E5),
        hex(0x8BBBDD),
        hex(0x65A0D3),
        hex(0x4682C3),
        hex(0x2E63AB),
        hex(0x204689),
        hex(0x172D60),
        hex(0x0E1A37),
    ],
};

/// Dark palette: paper dyed in primary, printed in canvas. The ramp is reversed so an idle core still sinks into the
/// background and a busy core still stands out most. The busy end stops at pale blue instead of going to white: with
/// the machine flat out, half the window is this colour.
const DARK: Ink = Ink {
    canvas: hex(0x16191C),
    panel: hex(0x22272B),
    rule: hex(0x434A4F),
    muted: hex(0xA2A89F),
    primary: hex(0xE9EAE3),
    accent: hex(0x86B8E6),
    danger: hex(0xF0674E),
    caution: hex(0xE2B32A),
    res: [hex(0x57A0E8), hex(0x70AC5B), hex(0xE072AA), hex(0x8772DC), hex(0x3CB2A5)],
    ramp: [
        hex(0x1F2B39),
        hex(0x0D3D68),
        hex(0x045188),
        hex(0x0265A5),
        hex(0x147BBE),
        hex(0x3191D3),
        hex(0x52A7E3),
        hex(0x76BDEE),
        hex(0x9ED2F5),
    ],
};

static CURRENT: AtomicBool = AtomicBool::new(false);
thread_local! {
    // Like `i18n::HERE`: tests run in parallel in one process.
    static HERE: Cell<bool> = const { Cell::new(false) };
}

pub fn dark() -> bool {
    if cfg!(test) { HERE.get() } else { CURRENT.load(Relaxed) }
}

/// Switches the palette. Colours are read through functions, so it changes at once; `install` or `restyle` puts it into
/// egui's style.
pub fn set_dark(on: bool) {
    if cfg!(test) { HERE.set(on) } else { CURRENT.store(on, Relaxed) }
}

fn ink() -> &'static Ink {
    if dark() { &DARK } else { &LIGHT }
}

pub fn canvas() -> Color32 {
    ink().canvas
}
pub fn panel() -> Color32 {
    ink().panel
}
pub fn rule() -> Color32 {
    ink().rule
}
pub fn muted() -> Color32 {
    ink().muted
}
pub fn primary() -> Color32 {
    ink().primary
}
pub fn accent() -> Color32 {
    ink().accent
}
pub fn danger() -> Color32 {
    ink().danger
}
pub fn caution() -> Color32 {
    ink().caution
}

pub fn hue(r: Res) -> Color32 {
    ink().res[r as usize]
}

/// `a` blended towards `b`, fully opaque: so contrast can be computed, and so overlapping fills do not darken.
pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = if t.is_finite() { t.clamp(0.0, 1.0) } else { 0.0 };
    let m = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u8;
    Color32::from_rgb(m(a.r(), b.r()), m(a.g(), b.g()), m(a.b(), b.b()))
}

/// Background of the selected row: the accent mixed into the paper, text on it keeps its colour.
pub fn picked() -> Color32 {
    mix(canvas(), accent(), if dark() { 0.20 } else { 0.15 })
}

/// Background of a number cell shaded by magnitude (0..1). Square root so small numbers still show; the ceiling is pale
/// enough that text on the cell stays readable.
pub fn tint(paper: Color32, r: Res, v: f32) -> Color32 {
    mix(paper, hue(r), 0.42 * if v.is_finite() { v.clamp(0.0, 1.0).sqrt() } else { 0.0 })
}

/// The veil behind a dialog. A dark background needs a heavier veil for it to look veiled.
pub fn veil() -> Color32 {
    Color32::from_black_alpha(if dark() { 140 } else { 60 })
}

static LUT: LazyLock<[[Color32; 256]; 2]> = LazyLock::new(|| [&LIGHT, &DARK].map(|ink| lut(&ink.ramp)));

fn lut(stops: &[Color32; 9]) -> [Color32; 256] {
    std::array::from_fn(|i| {
        let t = i as f32 / 255.0 * (stops.len() - 1) as f32;
        let k = (t as usize).min(stops.len() - 2);
        let f = t - k as f32;
        let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * f).round() as u8;
        let (a, b) = (stops[k], stops[k + 1]);
        Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
    })
}

/// `v` in 0..=1 (NaN and out of range values are clamped, NaN counts as 0).
pub fn ramp(v: f32) -> Color32 {
    let v = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
    LUT[usize::from(dark())][(v * 255.0).round() as usize]
}

#[derive(Clone, Copy)]
pub enum Face {
    Text,
    Strong,
    Display,
    Num,
    NumStrong,
}

const BRICOLAGE: &[u8] = include_bytes!("../assets/BricolageGrotesque.ttf");
const PLEX: &[u8] = include_bytes!("../assets/IBMPlexMono-Regular.ttf");
const PLEX_SEMI: &[u8] = include_bytes!("../assets/IBMPlexMono-SemiBold.ttf");

/// Bricolage defaults to wght 800, so coordinates must be set. `Text` sets them in the tweak, the other roles reset all
/// of them.
pub fn install(ctx: &eframe::egui::Context) {
    let mut fonts = FontDefinitions::empty();
    let mut bricolage = FontData::from_static(BRICOLAGE);
    bricolage.tweak.coords = VariationCoords::new(TEXT_AXES.iter().copied());
    fonts.font_data.insert("bricolage".into(), Arc::new(bricolage));
    fonts.font_data.insert("plex".into(), Arc::new(FontData::from_static(PLEX)));
    fonts.font_data.insert("plex-semi".into(), Arc::new(FontData::from_static(PLEX_SEMI)));
    fonts.families.insert(FontFamily::Proportional, vec!["bricolage".into()]);
    fonts.families.insert(FontFamily::Monospace, vec!["plex".into()]);
    fonts.families.insert(FontFamily::Name("plex-semi".into()), vec!["plex-semi".into()]);
    ctx.set_fonts(fonts);
    ctx.all_styles_mut(style);
    restyle(ctx);
}

/// Puts the current palette into egui's style, and into the window frame when the app draws the frame itself. KWin
/// draws the frame itself using the desktop's colours.
pub fn restyle(ctx: &eframe::egui::Context) {
    ctx.set_theme(if dark() { Theme::Dark } else { Theme::Light });
    ctx.all_styles_mut(|st| st.visuals = palette());
}

/// Corner rounding of buttons, inputs and the selected row. Data (heat cells, columns, bars) keeps square corners.
pub const ROUND: f32 = 4.0;

const TEXT_AXES: [(&[u8; 4], f32); 3] = [(b"opsz", 14.0), (b"wdth", 100.0), (b"wght", 450.0)];

fn axes(face: Face) -> &'static [(&'static [u8; 4], f32)] {
    match face {
        Face::Text | Face::Num | Face::NumStrong => &[],
        Face::Strong => &[(b"opsz", 14.0), (b"wdth", 100.0), (b"wght", 650.0)],
        Face::Display => &[(b"opsz", 48.0), (b"wdth", 75.0), (b"wght", 700.0)],
    }
}

fn family(face: Face) -> FontFamily {
    match face {
        Face::Text | Face::Strong | Face::Display => FontFamily::Proportional,
        Face::Num => FontFamily::Monospace,
        Face::NumStrong => FontFamily::Name("plex-semi".into()),
    }
}

pub fn rich(s: impl Into<String>, face: Face, size: f32, color: Color32) -> RichText {
    RichText::new(s).font(FontId::new(size, family(face))).color(color).variations(axes(face).iter().copied())
}

pub fn job(s: &str, face: Face, size: f32, color: Color32) -> LayoutJob {
    let format = TextFormat {
        font_id: FontId::new(size, family(face)),
        color,
        coords: VariationCoords::new(axes(face).iter().copied()),
        ..Default::default()
    };
    LayoutJob::single_section(s.to_owned(), format)
}

fn style(st: &mut Style) {
    st.text_styles = BTreeMap::from([
        (TextStyle::Small, FontId::new(11.0, FontFamily::Proportional)),
        (TextStyle::Body, FontId::new(15.0, FontFamily::Proportional)),
        (TextStyle::Button, FontId::new(15.0, FontFamily::Proportional)),
        (TextStyle::Heading, FontId::new(20.0, FontFamily::Proportional)),
        (TextStyle::Monospace, FontId::new(13.0, FontFamily::Monospace)),
    ]);
    st.animation_time = 0.0;
}

fn widget(bg: Color32, stroke: Color32, fg: Color32) -> WidgetVisuals {
    WidgetVisuals {
        bg_fill: bg,
        weak_bg_fill: bg,
        bg_stroke: Stroke::new(1.0, stroke),
        corner_radius: CornerRadius::same(ROUND as u8),
        fg_stroke: Stroke::new(1.0, fg),
        expansion: 0.0,
    }
}

fn palette() -> Visuals {
    let mut v = if dark() { Visuals::dark() } else { Visuals::light() };
    v.panel_fill = canvas();
    v.window_fill = canvas();
    v.faint_bg_color = panel();
    v.extreme_bg_color = panel();
    v.override_text_color = Some(primary());
    v.weak_text_color = Some(muted());
    v.hyperlink_color = accent();
    v.warn_fg_color = primary();
    v.error_fg_color = danger();
    v.window_stroke = Stroke::new(1.0, rule());
    v.window_corner_radius = CornerRadius::same(8);
    v.menu_corner_radius = CornerRadius::same(6);
    // The default 0.5 leaves text on a disabled button with a contrast of only 2:1.
    v.disabled_alpha = DISABLED;
    v.window_shadow = Shadow::NONE;
    v.popup_shadow = Shadow::NONE;
    v.selection.bg_fill = accent();
    v.selection.stroke = Stroke::new(1.0, canvas());
    v.widgets.noninteractive = widget(canvas(), rule(), muted());
    v.widgets.inactive = widget(panel(), rule(), primary());
    v.widgets.hovered = widget(panel(), accent(), primary());
    v.widgets.active = widget(rule(), primary(), primary());
    v.widgets.open = widget(panel(), rule(), primary());
    v
}

/// Opacity of a disabled button: muted text at this level still reaches 3:1 (there is a test).
const DISABLED: f32 = 0.72;

const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];

/// NaN, negative numbers and infinity all become 0.
fn sane(x: f64) -> f64 {
    if x.is_finite() && x > 0.0 { x } else { 0.0 }
}

/// Thousands grouping: "1272" becomes "1,272", in Vietnamese "1.272".
fn group(int: &str) -> String {
    let mut out = String::new();
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i).is_multiple_of(3) {
            out.push(lang().group);
        }
        out.push(c);
    }
    out
}

/// A decimal number in the current language: "1,272.4" or "1.272,4".
pub fn num(v: f64, dec: usize) -> String {
    let s = format!("{v:.dec$}");
    let (int, frac) = s.split_once('.').unwrap_or((s.as_str(), ""));
    let mut out = group(int);
    if dec > 0 {
        out.push(lang().dec);
        out.push_str(frac);
    }
    out
}

fn size(v: f64) -> String {
    let mut v = sane(v);
    let mut u = 0;
    // Move up a unit from 999.5 instead of waiting for 1024: "1,018 MiB" is longer than any other number and overflows
    // the column.
    while v >= 999.5 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    // Below 100 keep one decimal, from 100 up round to whole units.
    let dec = if u == 0 || v >= 99.95 { 0 } else { 1 };
    format!("{} {}", num(v, dec), UNITS[u])
}

pub fn bytes(b: u64) -> String {
    if b == 0 { "0".into() } else { size(b as f64) }
}

pub fn rate(bps: f32) -> String {
    format!("{}/s", size(bps as f64))
}

/// Below 10 keep one decimal, from 10 round. 9.96 rounds to 10, not to "10.0".
pub fn pct(v: f32) -> String {
    let v = sane(v as f64);
    if (v * 10.0).round() < 100.0 { format!("{}%", num(v, 1)) } else { format!("{}%", num(v.round(), 0)) }
}

pub fn count(n: u64) -> String {
    group(&n.to_string())
}

pub fn dur(secs: f64) -> String {
    let s = sane(secs) as u64;
    if s < 60 {
        trf("{s} s", &[("s", &s)])
    } else if s < 3600 {
        trf("{m} min", &[("m", &(s / 60))])
    } else {
        trf("{h} h {m} min", &[("h", &(s / 3600)), ("m", &format_args!("{:02}", s % 3600 / 60))])
    }
}

/// Wall time in the system time zone. Tests use a fixed UTC+7, so snapshot pictures do not change with the machine.
pub fn clock(wall: i64) -> String {
    let t = if cfg!(test) { wall.saturating_add(7 * 3600) } else { wall };
    // SAFETY: these functions only read t and write into a tm we allocate; failure is checked.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        #[cfg(unix)]
        let ok = !if cfg!(test) { libc::gmtime_r(&t, &mut tm) } else { libc::localtime_r(&t, &mut tm) }.is_null();
        #[cfg(windows)]
        let ok = if cfg!(test) { libc::gmtime_s(&mut tm, &t) } else { libc::localtime_s(&mut tm, &t) } == 0;
        if !ok {
            return "--:--:--".into();
        }
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
    }
}

#[cfg(test)]
pub mod testkit {
    use eframe::egui_wgpu::{RendererOptions, WgpuSetup, WgpuSetupExisting};
    use std::sync::{Arc, LazyLock};

    /// One device for all tests: the Vulkan driver sometimes crashes when many threads open a device at once, and
    /// opening once is faster. The iGPU adapter is pinned so it does not land on the discrete GPU or software.
    static GPU: LazyLock<WgpuSetupExisting> = LazyLock::new(|| {
        let mut setup = eframe::egui_wgpu::WgpuSetupCreateNew::without_display_handle();
        // OpenGL does not let several threads share one device.
        setup.instance_descriptor.backends = eframe::wgpu::Backends::VULKAN;
        setup.native_adapter_selector = Some(Arc::new(|adapters, _surface| {
            adapters
                .iter()
                .find(|a| a.get_info().device_type == eframe::wgpu::DeviceType::IntegratedGpu)
                .or(adapters.first())
                .cloned()
                .ok_or_else(|| "no adapter".to_owned())
        }));
        let state = egui_kittest::wgpu::create_render_state(WgpuSetup::CreateNew(setup), RendererOptions::PREDICTABLE);
        WgpuSetupExisting {
            // No backend enabled: egui would probe every card again through this instance for each test, which is
            // exactly where the driver crashes.
            instance: eframe::wgpu::Instance::new(eframe::wgpu::InstanceDescriptor {
                backends: eframe::wgpu::Backends::empty(),
                ..eframe::wgpu::InstanceDescriptor::new_without_display_handle()
            }),
            adapter: state.adapter,
            device: state.device,
            queue: state.queue,
        }
    });

    /// Harness for snapshots.
    pub fn harness(size: [f32; 2], ppp: f32) -> egui_kittest::HarnessBuilder<()> {
        egui_kittest::Harness::builder()
            .with_size(size)
            .with_pixels_per_point(ppp)
            .wgpu_setup(WgpuSetup::Existing(GPU.clone()))
            .with_context_setup(super::install)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luma(c: Color32) -> f32 {
        let lin = |x: u8| {
            let x = x as f32 / 255.0;
            if x <= 0.04045 { x / 12.92 } else { ((x + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
    }

    #[test]
    fn ramp_is_monotonic() {
        for on in [false, true] {
            set_dark(on);
            // The busier, the further from the background: the light palette gets darker, the dark one lighter.
            let ys: Vec<f32> = (0..256).map(|i| contrast(ramp(i as f32 / 255.0), canvas())).collect();
            // Not decreasing is enough: 8-bit rounding makes the two cells next to the stop (127 and 128) both #4682C3.
            assert!(ys.windows(2).skip(16).all(|w| w[1] >= w[0]), "dark={on}: brightness changes direction somewhere");
            assert!(ys[0] < 1.3 && ys[255] > 10.0, "dark={on}: {} {}", ys[0], ys[255]);
            assert_eq!(ramp(0.0), ink().ramp[0]);
            assert_eq!(ramp(1.0), ink().ramp[8]);
            assert_eq!(ramp(f32::NAN), ink().ramp[0]);
            assert_eq!(ramp(7.0), ink().ramp[8]);
        }
    }

    fn contrast(a: Color32, b: Color32) -> f32 {
        let (a, b) = (luma(a) + 0.05, luma(b) + 0.05);
        a.max(b) / a.min(b)
    }

    /// Every text and background pair in use passes WCAG AA, in both palettes (section 7.2).
    #[test]
    fn text_is_readable_in_both_palettes() {
        for on in [false, true] {
            set_dark(on);
            for (name, c) in [("primary", primary()), ("muted", muted()), ("accent", accent()), ("danger", danger())] {
                for (under, bg) in [("canvas", canvas()), ("panel", panel())] {
                    let k = contrast(c, bg);
                    assert!(k >= 4.5, "dark={on}: {name} on {under} is only {k:.2}");
                }
            }
            // The selected row and the most strongly shaded cell must still have readable text.
            for (name, c) in [("primary", primary()), ("muted", muted())] {
                let k = contrast(c, picked());
                assert!(k >= 4.5, "dark={on}: {name} on the selected row is only {k:.2}");
            }
            for r in [Res::Cpu, Res::Mem, Res::Gpu, Res::Disk, Res::Net] {
                for paper in [canvas(), panel(), picked()] {
                    let k = contrast(primary(), tint(paper, r, 1.0));
                    assert!(k >= 4.5, "dark={on}: primary on the strongest {r:?} cell is only {k:.2}");
                }
                let k = contrast(hue(r), panel());
                assert!(k >= 3.0, "dark={on}: the {r:?} line on panel is only {k:.2}");
            }
            let k = contrast(mix(canvas(), muted(), DISABLED), canvas());
            assert!(k >= 3.0, "dark={on}: disabled button text is only {k:.2}");
        }
    }

    #[test]
    fn bytes_at_the_edges() {
        assert_eq!(bytes(0), "0");
        assert_eq!(bytes(999), "999 B");
        assert_eq!(bytes(1000), "1.0 KiB");
        assert_eq!(bytes(1018 << 20), "1.0 GiB");
        assert_eq!(bytes((99.97 * 1024.0) as u64), "100 KiB");
        // No number is longer than 8 characters, unless it is over 999 TiB.
        assert!((0..(1u64 << 49)).step_by(1 << 38).chain(0..(1 << 21)).all(|b| bytes(b).chars().count() <= 8));
        assert_eq!(bytes(1024), "1.0 KiB");
        assert_eq!(bytes(1 << 40), "1.0 TiB");
        assert_eq!(bytes(512 << 20), "512 MiB");
        assert_eq!(bytes((18.4 * (1u64 << 30) as f64) as u64), "18.4 GiB");
    }

    #[test]
    fn rate_pct_count() {
        assert_eq!(rate(3.2 * (1 << 20) as f32), "3.2 MiB/s");
        assert_eq!(rate(f32::NAN), "0 B/s");
        assert_eq!(rate(-5.0), "0 B/s");
        assert_eq!(pct(3.4), "3.4%");
        assert_eq!(pct(9.95), "9.9%");
        assert_eq!(pct(9.96), "10%");
        assert_eq!(pct(10.0), "10%");
        assert_eq!(pct(12.0), "12%");
        assert_eq!(pct(f32::NAN), "0.0%");
        assert_eq!(pct(f32::INFINITY), "0.0%");
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        assert_eq!(count(1000), "1,000");
        assert_eq!(count(1272), "1,272");
    }

    #[test]
    fn dur_at_the_edges() {
        assert_eq!(dur(0.0), "0 s");
        assert_eq!(dur(59.0), "59 s");
        assert_eq!(dur(60.0), "1 min");
        assert_eq!(dur(11100.0), "3 h 05 min");
        assert_eq!(dur(f64::NAN), "0 s");
        assert_eq!(dur(-3.0), "0 s");
    }

    #[test]
    fn clock_format() {
        let s = clock(1_700_000_000);
        assert_eq!(s.len(), 8);
        assert_eq!(&s[2..3], ":");
        assert_eq!(&s[5..6], ":");
    }

    fn sample(ui: &mut eframe::egui::Ui) {
        let faces = [
            (Face::Text, "Text", 15.0),
            (Face::Strong, "Strong", 15.0),
            (Face::Display, "Display", 28.0),
            (Face::Num, "Num", 15.0),
            (Face::NumStrong, "NumStrong", 15.0),
        ];
        for (face, name, size) in faces {
            let s =
                format!("{name}: Trầm tích, ứng dụng, tiến trình, đĩa, mạng, nhiệt độ 87°C, đường ống nước Đà Nẵng");
            ui.label(rich(s, face, size, primary()));
        }
        ui.label(rich("0123456789 18,4 GiB", Face::Num, 15.0, primary()));
        ui.label(rich("0123456789 18,4 GiB", Face::NumStrong, 15.0, primary()));
        let (rect, _) = ui.allocate_exact_size(eframe::egui::vec2(256.0, 24.0), eframe::egui::Sense::hover());
        for i in 0..256 {
            let x = rect.left() + i as f32;
            let cell = eframe::egui::Rect::from_min_max(
                eframe::egui::pos2(x, rect.top()),
                eframe::egui::pos2(x + 1.0, rect.bottom()),
            );
            ui.painter().rect_filled(cell, 0.0, ramp(i as f32 / 255.0));
        }
        ui.label(rich("0 to 1", Face::Text, 11.0, muted()));
        let names = [
            ("canvas", canvas()),
            ("panel", panel()),
            ("rule", rule()),
            ("muted", muted()),
            ("primary", primary()),
            ("accent", accent()),
            ("danger", danger()),
            ("caution", caution()),
        ];
        for (name, c) in names {
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(eframe::egui::vec2(80.0, 20.0), eframe::egui::Sense::hover());
                ui.painter().rect_filled(r, 0.0, c);
                ui.painter().rect_stroke(
                    r,
                    0.0,
                    eframe::egui::Stroke::new(1.0, rule()),
                    eframe::egui::StrokeKind::Inside,
                );
                ui.label(rich(name, Face::Text, 13.0, primary()));
            });
        }
    }

    fn snap(name: &str, ppp: f32) {
        let mut h = testkit::harness([880.0, 640.0], ppp).build_ui(sample);
        h.run();
        h.snapshot(name);
    }

    #[test]
    fn snap_frame_1() {
        snap("snap_frame_1", 1.0);
    }

    #[test]
    fn snap_dark_frame() {
        set_dark(true);
        snap("snap_dark_frame", 1.0);
    }

    #[test]
    fn snap_frame_084() {
        snap("snap_frame_084", 0.84);
    }

    #[test]
    fn snap_frame_075() {
        snap("snap_frame_075", 0.75);
    }
}
