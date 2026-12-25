mod act;
mod apps;
mod collect;
mod compare;
mod diagnose;
#[cfg(test)]
mod fake;
mod gpu;
mod history;
mod i18n;
mod machine;
mod model;
mod net;
mod procs;
mod query;
mod strata;
mod tables;
mod theme;
mod ui;
mod units;

use eframe::egui_wgpu::WgpuSetup;
use i18n::{LANGS, key, tr, trf};
use model::{NetKind, Snapshot};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

const USAGE: &str = key("Usage: mach [--headless <seconds>] [--root <directory>] [--lang <code>]");

struct Args {
    headless: Option<u64>,
    root: PathBuf,
    lang: Option<String>,
}

/// `false`: an argument is wrong, print the usage. `Args` still keeps what was read before it, so the usage follows
/// `--lang`.
fn parse_args(mut it: impl Iterator<Item = String>) -> (Args, bool) {
    let mut a = Args { headless: None, root: "/".into(), lang: None };
    while let Some(flag) = it.next() {
        let read = match flag.as_str() {
            "--headless" => it.next().and_then(|v| v.parse().ok()).filter(|s| *s > 0).map(|s| a.headless = Some(s)),
            "--root" => it.next().map(PathBuf::from).filter(|p| p.is_dir()).map(|p| a.root = p),
            "--lang" => it.next().map(|v| a.lang = Some(v)),
            _ => None,
        };
        if read.is_none() {
            return (a, false);
        }
    }
    (a, true)
}

fn line(s: &Snapshot) -> String {
    let y = &s.sys;
    let temp = y.cpu.pkg_temp.map_or("-".into(), |t| format!("{t:.0}°C"));
    let (rx, tx) = y.nets.iter().filter(|n| n.kind == NetKind::Phys).fold((0.0, 0.0), |a, n| (a.0 + n.rx, a.1 + n.tx));
    let (r, w) = y.disk_io();
    trf(
        "{time} CPU {cpu} | processes {procs} | apps {apps} | RAM {used} / {total} | swap {swap} | PSI cpu {pc} ram {pm} disk {pd} | temp {temp} | net in {rx} out {tx} | disk read {r} write {w}",
        &[
            ("time", &theme::clock(s.wall)),
            ("cpu", &theme::pct(y.cpu.total)),
            ("procs", &theme::count(y.n_procs.into())),
            ("apps", &theme::count(s.apps.len() as u64)),
            ("used", &theme::bytes(y.mem.total.saturating_sub(y.mem.avail))),
            ("total", &theme::bytes(y.mem.total)),
            ("swap", &theme::bytes(y.mem.swap_used)),
            ("pc", &theme::pct(y.psi.cpu.some10)),
            ("pm", &theme::pct(y.psi.mem.some10)),
            ("pd", &theme::pct(y.psi.io.some10)),
            ("temp", &temp),
            ("rx", &theme::rate(rx)),
            ("tx", &theme::rate(tx)),
            ("r", &theme::rate(r)),
            ("w", &theme::rate(w)),
        ],
    )
}

fn unknown_lang(code: &str) -> String {
    let list = LANGS.map(|l| l.code).join(", ");
    trf("mach: unknown language \"{code}\". Available: {list}", &[("code", &code), ("list", &list)])
}

/// CPU seconds this whole process has used.
fn own_cpu_secs() -> f64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: pointer to a valid local variable.
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut t) };
    t.tv_sec as f64 + t.tv_nsec as f64 / 1e9
}

fn headless(root: PathBuf, secs: u64) {
    let shared = Arc::new(Mutex::new(history::Shared::default()));
    let (send, recv) = mpsc::channel();
    let start = Instant::now();
    collect::spawn(root, shared.clone(), move || {
        let _ = send.send(());
    });
    let mut out = std::io::stdout().lock();
    for _ in 0..secs {
        if recv.recv().is_err() {
            eprintln!("{}", tr("mach: the collector thread has stopped"));
            std::process::exit(1);
        }
        let text = shared.lock().unwrap_or_else(PoisonError::into_inner).hist.live().map(line);
        // The reader closed the pipe (e.g. `| head`): stop, do not panic.
        if writeln!(out, "{}", text.unwrap_or_default()).is_err() {
            return;
        }
    }
    std::thread::sleep(Duration::from_secs(secs).saturating_sub(start.elapsed()));
    let cpu = own_cpu_secs() / start.elapsed().as_secs_f64() * 100.0;
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let anon = status.lines().find_map(|l| l.strip_prefix("RssAnon:")).map_or("?", str::trim);
    let cpu = theme::num(cpu, 2);
    let summary = trf("mach: average CPU {cpu}% of one core, RssAnon {anon}", &[("cpu", &cpu), ("anon", &anon)]);
    let _ = writeln!(out, "{summary}");
}

fn main() -> eframe::Result {
    // The file first so the usage is also in the chosen language; `--lang` beats the file.
    if let Some(path) = i18n::file() {
        i18n::load(&path);
    }
    let (args, ok) = parse_args(std::env::args().skip(1));
    if let Some(code) = &args.lang
        && !i18n::set(code)
    {
        eprintln!("{}", unknown_lang(code));
        std::process::exit(2);
    }
    if !ok {
        eprintln!("{}", tr(USAGE));
        std::process::exit(2);
    }
    if let Some(secs) = args.headless {
        headless(args.root, secs);
        return Ok(());
    }
    let stat = std::env::var_os("MACH_STAT").is_some_and(|v| v == "1");
    // Its own thread, then exit directly: present can hang when the window is covered, so do not rely on frames.
    if let Some(secs) = std::env::var("MACH_EXIT").ok().and_then(|v| v.parse().ok()) {
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(secs));
            std::process::exit(0);
        });
    }

    let mut options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title(tr("mach"))
            .with_app_id("mach")
            .with_inner_size([1440.0, 900.0])
            .with_min_inner_size([640.0, 480.0])
            // ponytail: winit on Wayland ignores this flag, KWin decides focus itself. Only has an effect on X11.
            .with_active(!stat),
        system_font_fallback: true,
        ..Default::default()
    };
    // The default is HighPerformance: the app would run on the discrete GPU and skew its own GPU figures.
    if let WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
        setup.power_preference = eframe::wgpu::PowerPreference::LowPower;
    }

    let root = args.root;
    eframe::run_native(
        "mach",
        options,
        Box::new(move |cc| {
            let shared = Arc::new(Mutex::new(history::Shared::default()));
            let ctx = cc.egui_ctx.clone();
            // Schedule 1 ms instead of `request_repaint()`: the latter produces 2 frames per call.
            collect::spawn(root, shared.clone(), move || ctx.request_repaint_after(Duration::from_millis(1)));
            Ok(Box::new(ui::Mach::new(cc, shared, stat)))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> (Args, bool) {
        parse_args(a.iter().map(|s| s.to_string()))
    }

    #[test]
    fn lang_flag() {
        let (a, ok) = args(&["--lang", "vi"]);
        assert_eq!((a.lang.as_deref(), ok), (Some("vi"), true));
        assert!(!args(&["--lang"]).1, "a missing code prints the usage");
        assert_eq!(unknown_lang("xx"), "mach: unknown language \"xx\". Available: en, vi");
    }

    #[test]
    fn lang_before_a_bad_argument_still_applies() {
        for bad in ["--help", "--bad-argument", "--headless"] {
            let (a, ok) = args(&["--lang", "vi", bad]);
            assert_eq!((a.lang.as_deref(), ok), (Some("vi"), false), "{bad}");
        }
        let (a, ok) = args(&["--lang", "vi", "--headless", "0", "--lang", "en"]);
        assert_eq!((a.lang.as_deref(), ok), (Some("vi"), false), "stops at the first bad argument");
    }
}
