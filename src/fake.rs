//! Fake history shared by all snapshot tests.

use crate::history::History;
use crate::i18n::{Arg, Msg};
use std::sync::Arc;

/// Fake, deterministic history for snapshot pictures of the interface: `n` ticks of 1 second, seq 1..=n.
///
/// Stretches are placed by age (ticks counted from the newest one), so `n >= 300` is needed to see them all:
/// 0..40 Warn (low on RAM), 40..100 Ok, 100..160 Crit (thermal throttling), 160..220 Ok,
/// 220..224 gap (machine asleep), 224..300 Note (CPU busy), older is Ok.
pub fn fake(n: usize) -> History {
    use crate::model::*;
    const WALL0: i64 = 1_798_000_000;
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    use AppKind::{Command, Container, Desktop, Kernel, Service, Session, System};
    // (key, name, kind, comm, cmd, cpu % of one core, MiB, disk MiB/s, network MiB/s, gpu %)
    type Row = (&'static str, &'static str, AppKind, &'static str, &'static str, f32, u64, f32, f32, f32);
    type Lists = (Arc<[Proc]>, Arc<[App]>);
    #[rustfmt::skip]
    const APPS: [Row; 20] = [
        ("app:com.google.Chrome", "Google Chrome", Desktop, "chrome", "/opt/google/chrome/chrome --type=renderer --enable-features=WaylandWindowDecorations --lang=vi", 90.0, 4200, 0.4, 2.5, 12.0),
        ("app:firefox", "Firefox", Desktop, "firefox", "/usr/lib/firefox/firefox", 35.0, 2100, 0.2, 0.8, 3.0),
        ("cmd:cargo", "cargo", Command, "rustc", "rustc --crate-name mach --edition=2024 src/main.rs -C opt-level=3", 260.0, 900, 6.0, 0.0, 0.0),
        ("app:org.kde.kate", "Kate Advanced Text Editor", Desktop, "kate", "/usr/bin/kate /home/lan/Documents/quarterly report.md", 3.0, 310, 0.0, 0.0, 0.0),
        ("app:org.kde.konsole", "Konsole", Desktop, "konsole", "/usr/bin/konsole", 2.0, 140, 0.0, 0.0, 0.0),
        ("app:org.telegram.desktop", "Telegram", Desktop, "telegram-deskto", "/usr/bin/telegram-desktop", 4.0, 520, 0.0, 0.1, 0.0),
        ("app:code", "Visual Studio Code", Desktop, "code", "/usr/share/code/code --unity-launch", 22.0, 1500, 0.1, 0.0, 1.0),
        ("ctr:3f2a9c1b77d0", "postgres (podman 3f2a9c1b77d0)", Container, "postgres", "postgres: accounting autovacuum worker", 18.0, 760, 9.0, 0.3, 0.0),
        ("sys:ollama", "ollama", System, "ollama", "/usr/bin/ollama serve", 40.0, 3100, 0.0, 0.0, 55.0),
        ("svc:syncthing", "syncthing", Service, "syncthing", "/usr/bin/syncthing serve --no-browser", 6.0, 190, 2.0, 1.4, 0.0),
        ("svc:plasma-kwin_wayland", "plasma-kwin_wayland", Service, "kwin_wayland", "/usr/bin/kwin_wayland --xwayland", 9.0, 420, 0.0, 0.0, 7.0),
        ("svc:plasma-plasmashell", "Plasma Desktop Workspace", Service, "plasmashell", "/usr/bin/plasmashell --no-respawn", 5.0, 610, 0.0, 0.0, 2.0),
        ("svc:pipewire", "pipewire", Service, "pipewire", "/usr/bin/pipewire", 2.0, 40, 0.0, 0.0, 0.0),
        ("app:org.fcitx.Fcitx5", "Fcitx 5 Input Method", Desktop, "fcitx5", "/usr/bin/fcitx5 -d", 1.0, 60, 0.0, 0.0, 0.0),
        ("app:libreoffice-calc", "LibreOffice Calc (household budget for December)", Desktop, "soffice.bin", "/usr/lib/libreoffice/program/soffice.bin --calc", 2.0, 480, 0.0, 0.0, 0.0),
        ("sys:NetworkManager", "NetworkManager", System, "NetworkManager", "/usr/bin/NetworkManager --no-daemon", 0.5, 25, 0.0, 0.0, 0.0),
        ("sys:systemd-journald", "systemd-journald", System, "systemd-journal", "/usr/lib/systemd/systemd-journald", 0.8, 55, 0.3, 0.0, 0.0),
        ("cmd:ffmpeg", "ffmpeg", Command, "ffmpeg", "ffmpeg -i 'Summer holiday.mov' -c:v libx265 -crf 22 holiday.mkv", 120.0, 650, 4.0, 0.0, 0.0),
        ("session:2", "Login session 2", Session, "sddm-helper", "/usr/lib/sddm/sddm-helper", 0.1, 12, 0.0, 0.0, 0.0),
        ("kernel", "Linux kernel", Kernel, "kworker/u128:3", "", 1.5, 0, 0.0, 0.0, 0.0),
    ];

    // Two child processes per app, in the same order as APPS.
    #[rustfmt::skip]
    const CHILDREN: [[(&str, &str); 2]; 20] = [
        [("chrome_gpu", "/opt/google/chrome/chrome --type=gpu-process"), ("chrome_crashpad", "/opt/google/chrome/chrome_crashpad_handler --monitor-self")],
        [("Isolated Web Co", "/usr/lib/firefox/firefox -contentproc -isForBrowser"), ("WebExtensions", "/usr/lib/firefox/firefox -contentproc -parentBuildID 20261201")],
        [("cargo", "cargo build --release"), ("ld.lld", "ld.lld -o target/release/mach")],
        [("rust-analyzer", "rust-analyzer"), ("kioworker", "/usr/lib/kf6/kioworker file")],
        [("zsh", "/usr/bin/zsh"), ("htop", "htop -d 10")],
        [("QtWebEngineProc", "/usr/lib/qt6/QtWebEngineProcess --type=renderer"), ("xdg-dbus-proxy", "xdg-dbus-proxy --args=42")],
        [("code-renderer", "/usr/share/code/code --type=renderer"), ("node", "node /usr/share/code/resources/app/extensions/tsserver.js")],
        [("checkpointer", "postgres: checkpointer"), ("walwriter", "postgres: walwriter")],
        [("ollama_llama_se", "/usr/lib/ollama/runners/cuda/ollama_llama_server --model qwen3-8b"), ("nvidia-modprobe", "nvidia-modprobe -u")],
        [("syncthing-inoti", "/usr/bin/syncthing serve --inotify"), ("syncthingtray", "/usr/bin/syncthingtray --wait")],
        [("Xwayland", "Xwayland :1 -rootless"), ("kwin_killer_hel", "/usr/lib/kwin_killer_helper")],
        [("kded6", "/usr/bin/kded6"), ("ksystemstats", "/usr/bin/ksystemstats")],
        [("wireplumber", "/usr/bin/wireplumber"), ("pipewire-pulse", "/usr/bin/pipewire-pulse")],
        [("fcitx5-bamboo", "/usr/lib/fcitx5/bamboo-helper"), ("fcitx5-config", "fcitx5-configtool")],
        [("oosplash", "/usr/lib/libreoffice/program/oosplash --calc"), ("gpgconf", "gpgconf --list-dirs")],
        [("nm-dispatcher", "/usr/lib/nm-dispatcher"), ("wpa_supplicant", "/usr/bin/wpa_supplicant -u -s")],
        [("journalctl", "journalctl -f -u ollama"), ("systemd-userdbd", "/usr/lib/systemd/systemd-userdbd")],
        [("ffprobe", "ffprobe -show_streams 'Summer holiday.mov'"), ("tee", "tee encode.log")],
        [("startplasma-way", "/usr/bin/startplasma-wayland"), ("ssh-agent", "/usr/bin/ssh-agent -D")],
        [("kswapd0", ""), ("nvidia-modeset/", "")],
    ];

    let s = |x: &str| -> Str { x.into() };
    let keys: Vec<Str> = APPS.iter().map(|a| s(a.0)).collect();
    let names: Vec<Str> = APPS.iter().map(|a| s(a.1)).collect();
    let units: Vec<Arc<[Unit]>> = APPS
        .iter()
        .map(|a| {
            if a.2 == Kernel {
                return Arc::from([]);
            }
            let slice =
                if a.2 == System { "system.slice" } else { "user.slice/user-1000.slice/user@1000.service/app.slice" };
            // A few apps have several units: "×n" in the table and "and n more units" in the details pane.
            let n = match a.0 {
                "app:com.google.Chrome" => 2,
                "cmd:cargo" => 5,
                _ => 1,
            };
            let base = a.0.replace(':', "-");
            (0..n)
                .map(|i| {
                    let name = if i == 0 { format!("{base}.service") } else { format!("{base}-{i}.service") };
                    Unit { cg: s(&format!("/{slice}/{name}")), name: s(&name) }
                })
                .collect()
        })
        .collect::<Vec<Arc<[Unit]>>>();
    let (user, root) = (s("lan"), s("root"));
    let comm: Vec<[(Str, Str); 3]> =
        APPS.iter().zip(CHILDREN).map(|(a, [b, c])| [(a.3, a.4), b, c].map(|(name, cmd)| (s(name), s(cmd)))).collect();
    let cpu_model = s("13th Gen Intel(R) Core(TM) i9-13980HX");
    let disk_names = ["nvme0n1", "nvme1n1", "sda"].map(s);
    let net_names = ["enp0s31f6", "wlan0", "tailscale0", "veth*"].map(s);
    let gpu_names = [s("NVIDIA RTX A3500"), s("Intel UHD Graphics")];
    let mounts: Arc<[Mount]> = [
        ("/dev/nvme0n1p2", "/", "btrfs", 930, 512),
        ("/dev/nvme0n1p1", "/boot", "vfat", 2, 1),
        ("/dev/nvme1n1p1", "/home/lan/Data", "btrfs", 1863, 1490),
        ("/dev/sda1", "/run/media/lan/Family photo backup", "ext4", 3726, 2980),
    ]
    .map(|(dev, at, fs, total, used)| Mount { dev: s(dev), at: s(at), fs: s(fs), total: total * GIB, used: used * GIB })
    .into();
    let sensor_labels = ["Package id 0", "NVMe Composite", "Wi-Fi", "CPU fan", "GPU fan"].map(s);

    let mut hist = History::new();
    let mut wall = WALL0;
    let mut lists: Option<Lists> = None;
    let mut was_gap = false;
    for seq in 1..=n as u64 {
        let age = n as u64 - seq;
        let t = seq as f32;
        let gap = (220..224).contains(&age);
        let hot = (100..160).contains(&age);
        let busy = (224..300).contains(&age);
        let low_mem = age < 40;
        // RAM drains over the last 120 ticks, in step with Chrome swelling: 0 = plenty, 1 = out.
        let squeeze = 120u64.saturating_sub(age) as f32 / 120.0;
        let dt = match (gap, was_gap) {
            (true, false) => 600.0,
            (true, true) => 4.0,
            _ => 1.0,
        };
        wall += dt as i64;
        // Rates are 0 in the gap tick.
        let live = if gap { 0.0 } else { 1.0 };
        let wave = |period: f32, phase: f32| (t / period + phase).sin();

        let cores: Vec<Core> = (0..32)
            .map(|c| {
                let p = c < 16;
                let phase = c as f32 * 0.7;
                let mut load = if p { 34.0 } else { 20.0 } + 24.0 * wave(23.0, phase) + 14.0 * wave(7.0, phase * 2.7);
                // A few saturation spells: a periodic one on the P cores, the busy CPU stretch and the throttling
                // stretch.
                if (p && seq % 180 < 25) || busy || (hot && p) {
                    load = 100.0 - if c % 5 == 0 { 0.0 } else { 6.0 * (1.0 + wave(3.0, phase)) };
                }
                let load = load.clamp(1.0, 100.0) * live;
                let throttled = hot && p && live > 0.0;
                let top = if p { 5200.0 } else { 3900.0 };
                Core {
                    busy: load,
                    mhz: if throttled { 2400 } else { (800.0 + (top - 800.0) * load / 100.0) as u16 },
                    temp: Some((44.0 + load * 0.4 + if hot { 14.0 } else { 0.0 }) as i8),
                    kind: if p { CoreKind::P } else { CoreKind::E },
                    throttled,
                }
            })
            .collect();
        let total = cores.iter().map(|c| c.busy).sum::<f32>() / cores.len() as f32;

        // Like the real collector: processes and apps only change every 2 ticks, in between they share the same Arc.
        if lists.is_none() || seq % 2 == 1 || gap != was_gap {
            let mut procs = Vec::with_capacity(60);
            let mut apps = Vec::with_capacity(20);
            for (i, row) in APPS.iter().enumerate() {
                let &(_, _, kind, _, _, cpu, mib, io, net, gpu) = row;
                let mut app = App {
                    key: keys[i].clone(),
                    name: names[i].clone(),
                    kind,
                    units: units[i].clone(),
                    n_procs: 3,
                    io_cov: match (kind, row.0) {
                        (System, _) => Cov::None,
                        (_, "app:firefox") => Cov::Partial,
                        _ => Cov::Full,
                    },
                    psi: [0.0; 3],
                    guard: match (kind, row.0) {
                        (Kernel | System | Container | Session, _) => Guard::NoPerm,
                        (_, "app:org.kde.konsole") => Guard::Own,
                        (_, k) if k.starts_with("svc:p") || k.starts_with("app:org.fcitx") => Guard::Session,
                        _ => Guard::Free,
                    },
                    ..App::default()
                };
                for (j, share) in [0.6f32, 0.3, 0.1].into_iter().enumerate() {
                    // Real PIDs go up to 4 million (pid_max), so a third of the apps carry 7-digit PIDs.
                    let far = if i % 3 == 1 { 4_100_000 } else { 0 };
                    let pid = far + 900 + (i * 3 + j) as i32 * 37;
                    let swell = 1.0 + 0.45 * wave(13.0, (i * 3 + j) as f32);
                    let boost = if (busy || hot) && row.0 == "cmd:cargo" { 4.0 } else { 1.0 };
                    // Chrome swells during the low RAM stretch.
                    // The Note stretch: ffmpeg hits its CPUQuota ceiling.
                    let capped = busy && row.0 == "cmd:ffmpeg";
                    let grow = if i == 0 { (120u64.saturating_sub(age)) * 60 } else { 0 };
                    let mem = ((mib + grow) as f32 * share) as u64 * MIB;
                    let rate = share * swell * live * MIB as f32;
                    let system = matches!(kind, System | Kernel | Container | Session);
                    let p = Proc {
                        key: ProcKey { pid, start: 1000 + pid as u64 * 3 },
                        ppid: match (kind, j) {
                            (Kernel, _) => 2,
                            (_, 0) => 1,
                            _ => far + 900 + (i * 3) as i32 * 37,
                        },
                        uid: if system { 0 } else { 1000 },
                        user: if system { root.clone() } else { user.clone() },
                        name: comm[i][j].0.clone(),
                        cmd: comm[i][j].1.clone(),
                        app: keys[i].clone(),
                        state: if live > 0.0 && cpu * share * swell > 20.0 { b'R' } else { b'S' },
                        nice: if row.0 == "cmd:ffmpeg" { 10 } else { 0 },
                        threads: 1 + (i as u32 * 7 + j as u32 * 3) % 40,
                        last_cpu: ((i * 3 + j) % 32) as u16,
                        cpu: if capped { 200.0 * share } else { cpu * share * swell * boost } * live,
                        mem,
                        io_r: io * rate * 0.7,
                        io_w: io * rate * 0.3,
                        io_ok: !system,
                        net_rx: net * rate * 0.8,
                        net_tx: net * rate * 0.2,
                        net_ok: !system,
                        gpu: (gpu * share * swell * live).min(100.0),
                        gpu_mem: (gpu * share * 40.0) as u64 * MIB,
                    };
                    app.cpu += p.cpu;
                    app.mem += p.mem;
                    app.io_r += p.io_r;
                    app.io_w += p.io_w;
                    app.net_rx += p.net_rx;
                    app.net_tx += p.net_tx;
                    app.gpu += p.gpu;
                    app.gpu_mem += p.gpu_mem;
                    procs.push(p);
                }
                app.swap = (app.mem as f32 * (0.02 + 0.1 * squeeze)) as u64;
                app.power_share = (app.cpu / 1200.0).min(1.0);
                app.watts = Some(app.power_share * 80.0);
                if low_mem && i == 0 {
                    app.psi = [4.0, 18.0, 6.0];
                }
                if (busy || hot) && row.0 == "cmd:cargo" {
                    app.psi = [if hot { 41.0 } else { 18.0 }, 0.0, 3.0];
                }
                if row.0 == "cmd:ffmpeg" {
                    app.quota = Some(200.0);
                    app.throttled = if busy { 24.0 } else { 6.0 };
                }
                app.frozen = row.0 == "app:libreoffice-calc";
                apps.push(app);
            }
            apps.sort_by(|a, b| a.key.cmp(&b.key));
            // The contract of `Snapshot.procs`: sorted by pid.
            procs.sort_unstable_by_key(|p: &Proc| p.key.pid);
            lists = Some((procs.into(), apps.into()));
        }
        let Some((procs, apps)) = lists.clone() else { break };
        was_gap = gap;

        let psi = |some: f32, full: f32| Psi { some10: some, full10: full, some: some * live, full: full * live };
        let pkg = if hot { 97.0 } else { 48.0 + total * 0.35 };
        let mem_total = 64 * GIB;
        let roomy = 30.0 + 4.0 * wave(90.0, 0.0);
        let avail = ((roomy + (3.0 - roomy) * squeeze) * GIB as f32) as u64;
        let swap_used = GIB + 300 * MIB + (10.0 * squeeze * GIB as f32) as u64;
        let disks = disk_names
            .iter()
            .zip([(38.0, 41.0), (12.0, 36.0), (0.5, 29.0)])
            .enumerate()
            .map(|(i, (name, (base, temp)))| {
                let v = base * (1.0 + 0.8 * wave(11.0, i as f32 * 2.0)) * live;
                Disk {
                    name: name.clone(),
                    read: v * 0.7 * MIB as f32,
                    write: v * 0.3 * MIB as f32,
                    busy: (v * 0.9).min(100.0),
                    temp: Some(temp),
                }
            })
            .collect();
        let nets = net_names
            .iter()
            .zip([
                (NetKind::Phys, 1, 4.0, true),
                (NetKind::Phys, 1, 0.6, true),
                (NetKind::Tunnel, 1, 0.9, true),
                (NetKind::Virt, 5, 0.2, true),
            ])
            .enumerate()
            .map(|(i, (name, (kind, links, base, up)))| {
                let v = base * (1.0 + 0.9 * wave(17.0, i as f32)) * live * MIB as f32;
                Net { name: name.clone(), kind, links, rx: v, tx: v * 0.18, up }
            })
            .collect();
        let gpus = gpu_names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let util = (if i == 0 { 48.0 + 40.0 * wave(31.0, 0.0) } else { 14.0 + 9.0 * wave(19.0, 1.0) }) * live;
                Gpu {
                    name: name.clone(),
                    nvidia: i == 0,
                    util,
                    mem_used: if i == 0 { 5 * GIB + 200 * MIB } else { 600 * MIB },
                    mem_total: if i == 0 { 8 * GIB } else { 0 },
                    temp: (i == 0).then_some(46.0 + util * 0.3),
                    watts: (i == 0).then_some(18.0 + util * 0.8),
                    mhz: Some((600.0 + util * 12.0) as u16),
                    asleep: false,
                }
            })
            .collect();
        let fan = if hot { 4900.0 } else { 2100.0 + total * 12.0 };
        let sensors: Arc<[Sensor]> = sensor_labels
            .iter()
            .zip([(false, pkg), (false, 41.0), (false, 52.0), (true, fan.round()), (true, (fan * 0.9).round())])
            .map(|(label, (fan, value))| Sensor { label: label.clone(), fan, value })
            .collect();
        let watts = 22.0 + total * 0.9;

        let find = |key: &str| apps.iter().find(|a| &*a.key == key);
        let chrome = find(APPS[0].0).map_or(0, |a| a.mem + a.swap);
        let used = find(APPS[2].0).map_or(0.0, |a| f64::from(a.cpu) / 100.0);
        let text = |s: &str| Arg::Text(s.into());
        let waits =
            |who: &str, p| Msg::new("Waiting the longest: {a} ({p}).").with("a", text(who)).with("p", Arg::Pct(p));
        let uses = || Msg::new("Using the most: {a} {n} cores.").with("a", text("cargo")).with("n", Arg::Num(used, 1));
        let (level, cause, line, detail, focus) = if low_mem {
            (
                Level::Warn,
                Cause::Memory,
                Msg::new("Low on memory: programs spend {p} of their time waiting for it.").with("p", Arg::Pct(12.0)),
                vec![
                    Msg::new("Holding the most: {a} {x}.")
                        .with("a", text("Google Chrome"))
                        .with("x", Arg::Bytes(chrome)),
                    waits("Google Chrome", 18.0),
                ],
                Some(0),
            )
        } else if hot {
            (
                Level::Crit,
                Cause::Thermal,
                Msg::new("CPU is throttling from heat: {t}°C, held back {ms} ms every second.")
                    .with("t", Arg::Count(97))
                    .with("ms", Arg::Count(520)),
                vec![uses(), waits("cargo", 41.0)],
                Some(2),
            )
        } else if busy {
            (
                Level::Note,
                Cause::Quota,
                Msg::new("{a} is hitting its {q} CPU limit: held back {p} of the time.")
                    .with("a", text("ffmpeg"))
                    .with("q", Arg::Pct(200.0))
                    .with("p", Arg::Pct(24.0)),
                vec![uses(), waits("cargo", 18.0)],
                Some(2),
            )
        } else {
            let msg = Msg::new("CPU {total}, {avail} of RAM free, nothing is waiting.");
            let msg = msg.with("total", Arg::Pct(total)).with("avail", Arg::Bytes(avail));
            (Level::Ok, Cause::Fine, Msg::new("Running fine."), vec![msg], None)
        };

        let sys = Sys {
            uptime: 273_600.0 + (wall - WALL0) as f64,
            load: [total * 0.32, total * 0.28 + 1.0, total * 0.2 + 2.0],
            cpu: Cpu {
                model: cpu_model.clone(),
                total,
                user: total * 0.72,
                system: total * 0.22,
                iowait: total * 0.04,
                irq: total * 0.02,
                steal: 0.0,
                pkg_temp: Some(pkg),
                throttle_ms: if hot { 520.0 * live } else { 0.0 },
                running: 1 + (total / 4.0) as u32,
                blocked: u32::from(low_mem),
                cores,
            },
            mem: Mem {
                total: mem_total,
                avail,
                free: avail / 3,
                cached: avail / 2,
                anon: (mem_total - avail) * 3 / 4,
                shmem: GIB + 200 * MIB,
                dirty: 48 * MIB,
                swap_total: 16 * GIB,
                swap_used,
                zram: Some(Zram { orig: swap_used, compr: swap_used / 4, used: swap_used / 3 }),
                swap_in: if low_mem { 6.0 * MIB as f32 * live } else { 0.0 },
                swap_out: if low_mem { 14.0 * MIB as f32 * live } else { 0.0 },
                swap_disk: 0.0, // with zram, swap goes into zram first
                oom_60s: 0,
                oom_limit_60s: 0,
            },
            psi: Pressure {
                cpu: match () {
                    _ if hot => psi(34.0, 0.0),
                    _ if busy => psi(16.0, 0.0),
                    _ => psi(2.0 + total / 20.0, 0.0),
                },
                mem: if low_mem { psi(12.0, 3.0) } else { psi(0.0, 0.0) },
                io: psi(3.0 + 2.0 * wave(11.0, 0.0), 1.0),
                irq_full10: 0.2,
                ok: true,
            },
            disks,
            mounts: mounts.clone(),
            nets,
            gpus,
            sensors,
            bat: Some(Battery {
                status: BatStatus::Discharging,
                pct: 91.0 - 30.0 * t / (t + 3600.0),
                watts: Some(watts),
                health: Some(94.0),
                eta_min: Some(5400.0 / watts),
            }),
            power: Power { src: PowerSrc::Battery, watts: Some(watts), floor: Some(24.0) },
            n_procs: procs.len() as u32,
            n_threads: procs.iter().map(|p| p.threads).sum(),
            cov: Coverage {
                io_procs: (procs.iter().filter(|p| p.io_ok).count() as u32, procs.len() as u32),
                io_bytes: 0.82,
                net_bytes: 0.67,
            },
            sched_ext: None,
        };
        hist.push(Snapshot {
            seq,
            wall,
            dt,
            gap,
            sys,
            procs,
            apps,
            rest: Rest::default(),
            verdict: Verdict { level, cause, line, detail, focus: focus.and_then(|i: usize| keys.get(i).cloned()) },
        });
    }
    hist
}
