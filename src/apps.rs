//! Contract: docs/PLAN.md section 3.2 and section 5. Pure, no I/O, except that Namer reads .desktop files.

use crate::i18n::{key, lang, tr, trf};
use crate::model::{AppKind, Guard, Pid, Unit};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

/// `by_command`: collect.rs replaces key and name with the main command of the unit. For Command the key is
/// `cmd:<command>` and the name is `<command>`. For Container the name becomes `<command> (podman <12>)`. classify
/// only holds the place: key `cmd:` and name `?` are temporary values that never reach the interface if collect runs.
#[derive(Clone, Debug, Default)]
pub struct AppId {
    pub key: String,
    pub name: String,
    pub kind: AppKind,
    pub unit: Option<Unit>,
    pub by_command: bool,
}

/// Fixed names given by mach: the stored data is English, `display_name` translates when drawing.
pub const KERNEL: &str = key("Linux kernel");
pub const OUTSIDE: &str = key("Outside any cgroup");
const USER_SYSTEMD: &str = key("systemd (user session)");

/// The app name to show in the current language. Every place that prints an app name goes through here.
pub fn display_name<'a>(key: &str, name: &'a str) -> Cow<'a, str> {
    match key {
        "kernel" => tr(KERNEL).into(),
        "other" => tr(OUTSIDE).into(),
        "user-systemd" => tr(USER_SYSTEMD).into(),
        _ => match key.strip_prefix("session:") {
            Some(n) => trf("Login session {n}", &[("n", &n)]).into(),
            None => name.into(),
        },
    }
}

/// Turns the cgroup path `0::<cg>` into an app. `pid` and `ppid` are only used to spot the Linux kernel (root cgroup).
pub fn classify(cg: &str, pid: Pid, ppid: Pid) -> AppId {
    let comps: Vec<&str> = cg.split('/').filter(|c| !c.is_empty()).collect();
    let Some(last) = comps.len().checked_sub(1) else {
        let (key, name, kind) = if pid == 2 || ppid == 2 {
            ("kernel", KERNEL, AppKind::Kernel)
        } else {
            ("other", OUTSIDE, AppKind::Other)
        };
        return AppId { key: key.into(), name: name.into(), kind, unit: None, by_command: false };
    };
    // The unit is the first component that is not a slice or user@. A path with only slices takes the last slice.
    let ui = comps.iter().position(|c| !skipped(c)).unwrap_or(last);
    let raw = comps[ui];
    let in_user = comps[..ui].iter().any(|c| is_user_mgr(c));
    // The slice right above the unit: a DBus app sits in the slice app-dbus-:<a>.<b>-<id>.slice.
    let parent = if ui > 0 { unescape(comps[ui - 1]) } else { String::new() };
    let unit =
        Unit { name: Arc::from(raw), cg: Arc::from(comps[..=ui].iter().map(|c| format!("/{c}")).collect::<String>()) };
    let (key, name, kind, by_command) = match_unit(&unescape(raw), &parent, in_user);
    AppId { key, name, kind, unit: Some(unit), by_command }
}

fn skipped(c: &str) -> bool {
    c.ends_with(".slice") || is_user_mgr(c)
}

fn is_user_mgr(c: &str) -> bool {
    c.strip_prefix("user@").and_then(|r| r.strip_suffix(".service")).is_some_and(is_digits)
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// The pattern table of section 5, applied in order. Names are already decoded; returns (key, name, kind, by_command).
fn match_unit(unit: &str, parent: &str, in_user: bool) -> (String, String, AppKind, bool) {
    if let Some(id) = dbus_slice_id(parent).or_else(|| desktop_id(unit)) {
        // When an executable is opened directly the id is the whole path, so the name takes only the last part.
        let name = id.rsplit('/').find(|s| !s.is_empty()).unwrap_or(id);
        return (format!("app:{id}"), name.into(), AppKind::Desktop, false);
    }
    if unit.ends_with(".scope") && ["tmux-spawn-", "run-", "vte-spawn-"].iter().any(|p| unit.starts_with(p)) {
        return ("cmd:".into(), "?".into(), AppKind::Command, true);
    }
    if let Some(short) = container_id(unit) {
        return (format!("ctr:{short}"), format!("podman {short}"), AppKind::Container, true);
    }
    if let Some(n) = unit.strip_prefix("session-").and_then(|r| r.strip_suffix(".scope")).filter(|n| is_digits(n)) {
        return (format!("session:{n}"), format!("Login session {n}"), AppKind::Session, false);
    }
    if unit == "init.scope" && in_user {
        return ("user-systemd".into(), USER_SYSTEMD.into(), AppKind::Session, false);
    }
    if unit == "init.scope" {
        return ("sys:init".into(), "systemd (PID 1)".into(), AppKind::System, false);
    }
    // Two different prefixes: the system dbus-broker and the session one are two apps, not merged.
    let (kind, ns) = if in_user { (AppKind::Service, "svc") } else { (AppKind::System, "sys") };
    if let Some(stem) = unit_stem(unit) {
        match stem.split_once('@') {
            Some((t, _)) if !t.is_empty() => return (format!("{ns}:{t}@"), t.into(), kind, false),
            _ if !stem.is_empty() => return (format!("{ns}:{stem}"), stem.into(), kind, false),
            _ => {}
        }
    }
    (format!("unit:{unit}"), unit.into(), AppKind::Other, false)
}

/// `app-<id>-<number>.scope`, `app-<id>@<something>.service`, `app-<id>.service`. `-<number>` is only cut off for
/// `.scope`.
fn desktop_id(unit: &str) -> Option<&str> {
    let rest = unit.strip_prefix("app-")?;
    let (stem, scope) = match rest.strip_suffix(".scope") {
        Some(s) => (s, true),
        None => (rest.strip_suffix(".service")?, false),
    };
    let stem = stem.split_once('@').map_or(stem, |(id, _)| id);
    let id = match stem.rsplit_once('-') {
        Some((id, n)) if scope && is_digits(n) => id,
        _ => stem,
    };
    (!id.is_empty()).then_some(id)
}

/// The `app-dbus-:<a>.<b>-<id>.slice` slice of an app opened through DBus (Telegram).
fn dbus_slice_id(parent: &str) -> Option<&str> {
    let rest = parent.strip_prefix("app-dbus-:")?.strip_suffix(".slice")?;
    let (ver, id) = rest.split_once('-')?;
    let (a, b) = ver.split_once('.')?;
    (is_digits(a) && is_digits(b) && !id.is_empty()).then_some(id)
}

/// `libpod-<id>.scope` and its variants: returns the first 12 characters of the hex id.
fn container_id(unit: &str) -> Option<&str> {
    // Podman spawns a temporary service for each healthcheck: `libpod-healthcheck-<id64>-<hex>.service`.
    let check = unit.strip_prefix("libpod-healthcheck-").and_then(|r| r.split_once('-')).map(|(id, _)| id);
    let id = check.or_else(|| {
        let stem = unit.strip_suffix(".scope")?;
        ["libpod-conmon-", "libpod-", "docker-", "crio-"].iter().find_map(|p| stem.strip_prefix(p))
    })?;
    if id.len() < 12 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    id.get(..12)
}

/// `<name>.service|.scope|.socket|.mount`, the part after `@` dropped.
fn unit_stem(unit: &str) -> Option<&str> {
    [".service", ".scope", ".socket", ".mount"].iter().find_map(|s| unit.strip_suffix(s))
}

/// Decode `\xNN` into bytes and reassemble them as UTF-8. Bad bytes become U+FFFD. A truncated `\x2` is kept as is.
pub fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && b.get(i + 1) == Some(&b'x')
            && let Some(v) = b.get(i + 2..i + 4).and_then(hex_byte)
        {
            out.push(v);
            i += 4;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_byte(h: &[u8]) -> Option<u8> {
    if h.len() == 2 && h.iter().all(u8::is_ascii_hexdigit) {
        std::str::from_utf8(h).ok().and_then(|t| u8::from_str_radix(t, 16).ok())
    } else {
        None
    }
}

/// Protection rules, checked in order. `unit.cg` and `own_cg` are compared by component: `/a/b` is not a parent of
/// `/a/bc`.
pub fn guard(key: &str, unit: &Unit, own_cg: &str, uid: u32) -> Guard {
    let cg: &str = &unit.cg;
    if own_cg.strip_prefix(cg).is_some_and(|r| r.is_empty() || r.starts_with('/')) {
        return Guard::Own;
    }
    let prefix = format!("/user.slice/user-{uid}.slice/user@{uid}.service/");
    let Some(rest) = cg.strip_prefix(prefix.as_str()) else {
        return Guard::NoPerm;
    };
    if !rest.starts_with("app.slice/") && !rest.starts_with("user.slice/libpod-") {
        return Guard::Session;
    }
    // ponytail: hard-coded list from section 5, add a line here when a new app needs protecting.
    const SESSION_KEYS: [&str; 10] = [
        "svc:dbus",
        "svc:dconf",
        "svc:xdg-desktop-portal",
        "svc:plasma-",
        "svc:pipewire",
        "svc:wireplumber",
        "app:org.freedesktop.",
        "app:org.a11y.",
        "app:org.kde.kwalletd",
        "app:org.fcitx.",
    ];
    if SESSION_KEYS.iter().any(|p| key.starts_with(p)) { Guard::Session } else { Guard::Free }
}

/// Display names from .desktop files. Misses are cached too.
pub struct Namer {
    dirs: Vec<PathBuf>,
    // ponytail: the cache is only cleared on a language change, an app renamed mid-session needs mach reopened. Add
    // mtime when someone needs it.
    cache: HashMap<String, Option<String>>,
    /// The language of the names in `cache`.
    lang: &'static str,
}

impl Namer {
    pub fn new(xdg_dirs: Vec<PathBuf>) -> Self {
        Self { dirs: xdg_dirs, cache: HashMap::new(), lang: lang().code }
    }

    pub fn desktop(&mut self, id: &str) -> Option<String> {
        if self.lang != lang().code {
            self.lang = lang().code;
            self.cache.clear();
        }
        if let Some(v) = self.cache.get(id) {
            return v.clone();
        }
        let v = self.lookup(id);
        self.cache.insert(id.to_string(), v.clone());
        v
    }

    fn lookup(&self, id: &str) -> Option<String> {
        // The id comes from a cgroup name, do not let it escape the base directory.
        if id.is_empty() || id.contains('/') {
            return None;
        }
        self.dirs.iter().find_map(|d| {
            let text = std::fs::read_to_string(d.join(format!("{id}.desktop"))).ok()?;
            desktop_name(&text, self.lang)
        })
    }
}

/// Reads only the `[Desktop Entry]` group, not the `Name` of a `[Desktop Action …]`. `Name[<code>]` beats `Name`.
fn desktop_name(text: &str, code: &str) -> Option<String> {
    let (mut local, mut plain): (Option<&str>, Option<&str>) = (None, None);
    let mut in_entry = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim();
        if v.is_empty() {
            continue;
        }
        match k.trim().strip_prefix("Name") {
            Some("") => plain = plain.or(Some(v)),
            Some(tag) if tag.strip_prefix('[').and_then(|t| t.strip_suffix(']')) == Some(code) => {
                local = local.or(Some(v));
            }
            _ => {}
        }
    }
    local.or(plain).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    const U: &str = "/user.slice/user-1000.slice/user@1000.service";
    const KONSOLE_OWN: &str = "/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.kde.konsole-9080.scope";
    const HEX64: &str = "3f2a9c1b77d0aa11bb22cc33dd44ee55ff66778899aabbccddeeff0011223344";

    fn cls(cg: &str) -> AppId {
        classify(cg, 100, 1)
    }

    /// (cg, key, name, kind, verbatim unit name, cg of the unit). Numbers worked out by hand from the section 5 table.
    fn check(cg: &str, key: &str, name: &str, kind: AppKind, unit: &str, unit_cg: &str) {
        let id = cls(cg);
        assert_eq!(id.key, key, "key of {cg}");
        assert_eq!(id.name, name, "name of {cg}");
        assert_eq!(id.kind, kind, "kind of {cg}");
        let u = id.unit.expect("there must be a unit");
        assert_eq!(&*u.name, unit, "unit name of {cg}");
        assert_eq!(&*u.cg, unit_cg, "unit cg of {cg}");
    }

    #[test]
    fn table_desktop_rows() {
        let chrome = format!("{U}/app.slice/app-com.google.Chrome-9076.scope");
        check(
            &chrome,
            "app:com.google.Chrome",
            "com.google.Chrome",
            AppKind::Desktop,
            "app-com.google.Chrome-9076.scope",
            &chrome,
        );

        let kate = format!("{U}/app.slice/app-org.kde.kate@83fb1234.service");
        check(&kate, "app:org.kde.kate", "org.kde.kate", AppKind::Desktop, "app-org.kde.kate@83fb1234.service", &kate);

        // The unit name keeps \x2d verbatim, only key and name are decoded.
        let fx = format!(r"{U}/app.slice/app-firefox\x2ddeveloper\x2dedition@1c0e.service");
        check(
            &fx,
            "app:firefox-developer-edition",
            "firefox-developer-edition",
            AppKind::Desktop,
            r"app-firefox\x2ddeveloper\x2dedition@1c0e.service",
            &fx,
        );

        // The parent slice app-dbus-:… decides the key, not the service name dbus-:…@0.service.
        let tg = format!(
            r"{U}/app.slice/app-dbus\x2d:1.2\x2dorg.telegram.desktop.slice/dbus-:1.2-org.telegram.desktop@0.service"
        );
        check(
            &tg,
            "app:org.telegram.desktop",
            "org.telegram.desktop",
            AppKind::Desktop,
            "dbus-:1.2-org.telegram.desktop@0.service",
            &tg,
        );

        // tab(...) is below the unit: Unit.cg stops at the konsole scope and leaves out the tab.
        let tab = format!("{KONSOLE_OWN}/tab(9238).scope");
        check(
            &tab,
            "app:org.kde.konsole",
            "org.kde.konsole",
            AppKind::Desktop,
            "app-org.kde.konsole-9080.scope",
            KONSOLE_OWN,
        );

        // The trailing number is only cut off for .scope.
        assert_eq!(cls(&format!("{U}/app.slice/app-org.kde.konsole-80282.scope")).key, "app:org.kde.konsole");
        let d = format!("{U}/app.slice/app-org.kde.discover.notifier@autostart.service");
        assert_eq!(cls(&d).key, "app:org.kde.discover.notifier");
        let own = classify(&format!(r"{U}/app.slice/app-\x2fhome\x2flan\x2fbin\x2fmach@1c0e.service"), 9, 1);
        assert_eq!((own.key.as_str(), own.name.as_str()), ("app:/home/lan/bin/mach", "mach"));
        let op = format!(r"{U}/app.slice/app-1password\x2dxwayland@autostart.service");
        let id = cls(&op);
        assert_eq!((id.key.as_str(), id.name.as_str()), ("app:1password-xwayland", "1password-xwayland"));
    }

    #[test]
    fn table_other_rows() {
        let cmd = format!("{U}/app.slice/tmux-spawn-512ab826-aaaa.scope");
        let id = cls(&cmd);
        assert_eq!(id.kind, AppKind::Command);
        assert!(id.by_command);
        assert!(id.key.starts_with("cmd:"), "temporary cmd key: {}", id.key);

        let ctr = format!("/machine.slice/libpod-{HEX64}.scope/container");
        let id = cls(&ctr);
        assert_eq!(id.key, "ctr:3f2a9c1b77d0");
        assert_eq!(id.kind, AppKind::Container);
        assert!(id.by_command);
        let conmon = format!("/machine.slice/libpod-conmon-{HEX64}.scope");
        assert_eq!(cls(&conmon).key, "ctr:3f2a9c1b77d0");

        let sess = "/user.slice/user-1000.slice/session-2.scope";
        check(sess, "session:2", "Login session 2", AppKind::Session, "session-2.scope", sess);

        let init = format!("{U}/init.scope");
        check(&init, "user-systemd", "systemd (user session)", AppKind::Session, "init.scope", &init);

        let getty = "/system.slice/system-getty.slice/getty@tty1.service";
        check(getty, "sys:getty@", "getty", AppKind::System, "getty@tty1.service", getty);

        let kwin = format!("{U}/session.slice/plasma-kwin_wayland.service");
        check(
            &kwin,
            "svc:plasma-kwin_wayland",
            "plasma-kwin_wayland",
            AppKind::Service,
            "plasma-kwin_wayland.service",
            &kwin,
        );

        // Several instances of drkonqi merge into one key.
        let d1 = format!("{U}/app.slice/drkonqi-coredump-launcher@39-557257-0.service");
        let d2 = format!("{U}/app.slice/drkonqi-coredump-launcher@40-557258-0.service");
        check(
            &d1,
            "svc:drkonqi-coredump-launcher@",
            "drkonqi-coredump-launcher",
            AppKind::Service,
            "drkonqi-coredump-launcher@39-557257-0.service",
            &d1,
        );
        assert_eq!(cls(&d2).key, "svc:drkonqi-coredump-launcher@");

        check("/init.scope", "sys:init", "systemd (PID 1)", AppKind::System, "init.scope", "/init.scope");
        // The same unit name in the system and in the session must give two different apps.
        let user = "/user.slice/user-1000.slice/user@1000.service/session.slice/dbus-broker.service";
        assert_eq!(cls("/system.slice/dbus-broker.service").key, "sys:dbus-broker");
        assert_eq!(cls(user).key, "svc:dbus-broker");

        // A .service suffix with no name must not give an empty key.
        let empty = format!("{U}/app.slice/app-.service");
        let id = cls(&empty);
        assert!(!id.key.is_empty() && !id.name.is_empty());
        assert_ne!(id.kind, AppKind::Desktop);

        let weird = format!("{U}/app.slice/foo.weird");
        check(&weird, "unit:foo.weird", "foo.weird", AppKind::Other, "foo.weird", &weird);

        // A process directly inside a slice: the unit is the last slice.
        check(
            "/user.slice/user-1000.slice",
            "unit:user-1000.slice",
            "user-1000.slice",
            AppKind::Other,
            "user-1000.slice",
            "/user.slice/user-1000.slice",
        );
    }

    #[test]
    fn kernel_and_root() {
        assert_eq!(classify("/", 2, 0).key, "kernel");
        assert_eq!(classify("/", 1234, 2).kind, AppKind::Kernel);
        let other = classify("/", 7, 1);
        assert_eq!((other.key.as_str(), other.kind), ("other", AppKind::Other));
        assert!(other.unit.is_none());
    }

    #[test]
    fn unescape_cases() {
        assert_eq!(unescape(r"app-firefox\x2ddeveloper\x2dedition"), "app-firefox-developer-edition");
        assert_eq!(unescape(r"\x2d"), "-");
        assert_eq!(unescape(r"\x2f"), "/");
        // U+1EBF is e1 ba bf, the three bytes must join back into exactly one character.
        assert_eq!(unescape(r"\xe1\xba\xbf"), "ế");
        assert_eq!(unescape(r"Ch\xc3\xa0o"), "Chào");
        assert_eq!(unescape("Chào"), "Chào");
        assert_eq!(unescape(r"\xff"), "\u{FFFD}");
        assert_eq!(unescape(r"\xc3"), "\u{FFFD}");
        assert_eq!(unescape(r"\x2"), r"\x2");
        assert_eq!(unescape(r"ab\x"), r"ab\x");
        assert_eq!(unescape(r"\xzz"), r"\xzz");
        assert_eq!(unescape(r"\x+a"), r"\x+a");
    }

    fn g(cg: &str, own: &str, uid: u32) -> Guard {
        let id = cls(cg);
        guard(&id.key, &id.unit.expect("has a unit"), own, uid)
    }

    #[test]
    fn guard_rules() {
        let other = format!("{U}/app.slice/app-org.kde.kate@83fb.service");
        // Telegram opened through DBus does not fall under rule 4.
        let tg = format!(
            r"{U}/app.slice/app-dbus\x2d:1.2\x2dorg.telegram.desktop.slice/dbus-:1.2-org.telegram.desktop@0.service"
        );
        assert_eq!(g(&tg, KONSOLE_OWN, 1000), Guard::Free);
        let chrome = format!("{U}/app.slice/app-com.google.Chrome-9076.scope");
        assert_eq!(g(&chrome, &other, 1000), Guard::Free);

        // Rule 3: session.slice, init.scope.
        let kwin = format!("{U}/session.slice/plasma-kwin_wayland.service");
        assert_eq!(g(&kwin, KONSOLE_OWN, 1000), Guard::Session);
        let dbus = format!("{U}/session.slice/dbus-broker.service");
        assert_eq!(g(&dbus, KONSOLE_OWN, 1000), Guard::Session);
        let pw = format!("{U}/session.slice/pipewire.service");
        assert_eq!(g(&pw, KONSOLE_OWN, 1000), Guard::Session);
        let init = format!("{U}/init.scope");
        assert_eq!(g(&init, KONSOLE_OWN, 1000), Guard::Session);

        // Rule 4 inside app.slice: plasma, dbus, fcitx5, pipewire, portal.
        let plasma = format!("{U}/app.slice/plasma-plasmashell.service");
        assert_eq!(g(&plasma, KONSOLE_OWN, 1000), Guard::Session);
        let dbus_app = format!("{U}/app.slice/dbus-broker.service");
        assert_eq!(g(&dbus_app, KONSOLE_OWN, 1000), Guard::Session);
        let fcitx = format!("{U}/app.slice/app-org.fcitx.Fcitx5@autostart.service");
        assert_eq!(g(&fcitx, KONSOLE_OWN, 1000), Guard::Session);
        let pw_app = format!("{U}/app.slice/pipewire.service");
        assert_eq!(g(&pw_app, KONSOLE_OWN, 1000), Guard::Session);
        let portal = format!("{U}/app.slice/app-org.freedesktop.portal.Desktop.service");
        assert_eq!(g(&portal, KONSOLE_OWN, 1000), Guard::Session);

        // Rule 1: the tmux scope that holds mach, and everything below it.
        let tmux = format!("{U}/app.slice/tmux-spawn-512ab826.scope");
        assert_eq!(g(&tmux, &tmux, 1000), Guard::Own);
        assert_eq!(g(&tmux, &format!("{tmux}/x.scope"), 1000), Guard::Own);
        // By component: tmux-spawn-1 is not a parent of tmux-spawn-12.
        let t1 = format!("{U}/app.slice/tmux-spawn-1.scope");
        let t12 = format!("{U}/app.slice/tmux-spawn-12.scope");
        assert_eq!(g(&t1, &t12, 1000), Guard::Free);
        assert_eq!(g(&t12, &t1, 1000), Guard::Free);
        assert_eq!(g(&format!("{KONSOLE_OWN}/tab(9238).scope"), KONSOLE_OWN, 1000), Guard::Own);

        // Rule 2: system services and other uids are both NoPerm.
        let getty = "/system.slice/system-getty.slice/getty@tty1.service";
        assert_eq!(g(getty, KONSOLE_OWN, 1000), Guard::NoPerm);
        assert_eq!(g(&chrome, &other, 1001), Guard::NoPerm);

        // Rootless containers are not caught by rule 3.
        let ctr = format!("{U}/user.slice/libpod-{HEX64}.scope");
        assert_eq!(g(&ctr, KONSOLE_OWN, 1000), Guard::Free);
    }

    #[test]
    fn namer_reads_desktop_file() {
        let dir = std::env::temp_dir().join(format!("mach-apps-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        // The Action comes before the main group and has its own Name[vi], so it must be skipped.
        std::fs::write(
            dir.join("org.test.Both.desktop"),
            "[Desktop Action New]\nName[vi]=Cửa sổ mới\nName=New\n\n[Desktop Entry]\nName=Test App\nName[vi]=Ứng dụng thử\n",
        ).unwrap();
        std::fs::write(
            dir.join("org.test.Plain.desktop"),
            "[Desktop Action New]\nName[vi]=Wrong\n\n[Desktop Entry]\nName=Plain App\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("org.test.OnlyAction.desktop"),
            "[Desktop Entry]\nGenericName=Trình duyệt\n[Desktop Action X]\nName[vi]=Wrong\n",
        )
        .unwrap();

        let mut n = Namer::new(vec![dir.clone()]);
        assert_eq!(n.desktop("org.test.Both").as_deref(), Some("Test App"));
        // After a language change the remembered names must be read again, and the same after changing back.
        assert!(crate::i18n::set("vi"));
        assert_eq!(n.desktop("org.test.Both").as_deref(), Some("Ứng dụng thử"));
        assert_eq!(display_name("session:2", "Login session 2"), "Phiên đăng nhập 2");
        assert_eq!(display_name("kernel", KERNEL), "Nhân Linux");
        assert_eq!(display_name("app:firefox", "Firefox"), "Firefox");
        assert!(crate::i18n::set("en"));
        assert_eq!(n.desktop("org.test.Both").as_deref(), Some("Test App"));
        assert_eq!(display_name("session:2", "Login session 2"), "Login session 2");
        assert_eq!(n.desktop("org.test.Plain").as_deref(), Some("Plain App"));
        assert_eq!(n.desktop("org.test.OnlyAction"), None);
        assert_eq!(n.desktop("../etc/passwd"), None);

        // Negative cache: a file that arrives later is not seen by the same Namer.
        assert_eq!(n.desktop("org.test.Late"), None);
        std::fs::write(dir.join("org.test.Late.desktop"), "[Desktop Entry]\nName=Late\n").unwrap();
        assert_eq!(n.desktop("org.test.Late"), None);
        assert_eq!(Namer::new(vec![dir.clone()]).desktop("org.test.Late").as_deref(), Some("Late"));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Scan the real /proc, read only. Run: cargo test -- --ignored --nocapture machine_scan
    #[test]
    #[cfg(target_os = "linux")]
    #[ignore]
    fn machine_scan() {
        use std::os::unix::fs::MetadataExt;
        let own = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        let own_cg = own.lines().find_map(|l| l.strip_prefix("0::")).unwrap_or("/").to_string();
        let uid = std::fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(0);
        let rank = |g: Guard| match g {
            Guard::Free => 0,
            Guard::NoPerm => 1,
            Guard::Session => 2,
            Guard::Own => 3,
        };
        // key -> (kind, strictest guard, process count, unit names)
        type Row = (AppKind, Guard, u32, std::collections::BTreeSet<String>);
        let mut apps: std::collections::BTreeMap<String, Row> = Default::default();
        let mut procs = 0u32;
        for ent in std::fs::read_dir("/proc").expect("read /proc").flatten() {
            let Some(pid) = ent.file_name().to_str().and_then(|s| s.parse::<Pid>().ok()) else { continue };
            let Ok(cgtxt) = std::fs::read_to_string(format!("/proc/{pid}/cgroup")) else { continue };
            let Some(cg) = cgtxt.lines().find_map(|l| l.strip_prefix("0::")) else { continue };
            // ppid is the 4th field of stat, counted after the last ')' of comm.
            let ppid = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().nth(1)?.parse().ok()))
                .unwrap_or(0);
            let id = classify(cg, pid, ppid);
            assert!(!id.key.is_empty() && !id.name.is_empty());
            procs += 1;
            let g = id.unit.as_ref().map_or(Guard::Free, |u| guard(&id.key, u, &own_cg, uid));
            let e = apps.entry(id.key.clone()).or_insert((id.kind, Guard::Free, 0, Default::default()));
            if rank(g) > rank(e.1) {
                e.1 = g;
            }
            e.2 += 1;
            if let Some(u) = &id.unit {
                e.3.insert(u.name.to_string());
            }
        }
        println!("procs {procs}, apps {}", apps.len());
        for (key, (kind, g, n, units)) in &apps {
            println!("{key:<40} {kind:?} {g:?} procs={n} units={}", units.len());
        }
    }
}
