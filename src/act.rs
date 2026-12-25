//! Signals, renice, systemctl --user. Contract: docs/PLAN.md section 3.2 and the end of section 5.

use crate::apps;
use crate::collect::parse_ranges;
use crate::i18n::{key, tr, trf};
use crate::model::{App, Guard, Pid, ProcKey};
use crate::procs::{affinity, cpu_set, parse_pid_stat};
use std::collections::HashSet;
use std::fs::File;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Read, Seek};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sig {
    Term,
    Kill,
    Stop,
    Cont,
}

#[derive(Debug)]
pub enum Action {
    Signal(ProcKey, Sig),
    Renice(ProcKey, i8),
    /// % of one core, held by `cpu.max`. None: remove every limit. Replaces the core count if there is one.
    Quota(App, Option<u32>),
    /// Confine the app to this many CPUs, replacing the percentage if there is one. The kernel makes every scheduler
    /// obey it, including sched_ext ones that ignore `cpu.max`.
    Cores(App, u32),
    Freeze(App, bool),
    End(App),
}

const ENDED: &str = key("The process has already ended.");
const NOT_YOURS: &str = key("Not allowed: this process belongs to another user.");
const SYSTEMCTL: [&str; 2] = ["systemctl", "--user"];
const TIMEOUT: Duration = Duration::from_secs(5);

/// An error is a sentence for the user to read, in the current language.
pub fn run(a: &Action) -> Result<(), String> {
    match a {
        Action::Signal(k, s) => signal(*k, *s),
        Action::Renice(k, n) => renice(*k, *n),
        Action::Quota(..) | Action::Cores(..) | Action::Freeze(..) | Action::End(_) => {
            // SAFETY: both functions only read and take no pointers.
            let (uid, ncpu) = unsafe { (libc::getuid(), libc::sysconf(libc::_SC_NPROCESSORS_ONLN)) };
            let ncpu = u32::try_from(ncpu).unwrap_or(1).max(1);
            let plan = plan(a, own_cgroup().as_deref(), uid, ncpu)?;
            // One thread per action: if two overlap there is no telling which one wins.
            static ONE: Mutex<()> = Mutex::new(());
            let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
            // `plan` has checked every unit and its cgroup.
            match a {
                Action::Cores(app, n) => {
                    // Half limited is worse than either: if one thread cannot be touched, give everything back.
                    pin(app, Some(*n as usize)).inspect_err(|_| _ = pin(app, None))?;
                    if app.quota.is_some() { execute(&SYSTEMCTL, &plan, TIMEOUT) } else { Ok(()) }
                }
                Action::Quota(app, _) => {
                    let freed = pin(app, None);
                    execute(&SYSTEMCTL, &plan, TIMEOUT).and(freed)
                }
                _ => execute(&SYSTEMCTL, &plan, TIMEOUT),
            }
        }
    }
}

// ---- Process ----

fn is_kernel_thread(pid: Pid, ppid: Pid) -> bool {
    pid == 2 || ppid == 2
}

/// Open the pidfd FIRST and only then compare starttime: from there the fd points at the checked process,
/// even if the PID is reused.
fn target(k: ProcKey) -> Result<OwnedFd, String> {
    if k.pid <= 1 {
        return Err(tr("The system's root process is off limits.").into());
    }
    if u32::try_from(k.pid).is_ok_and(|p| p == std::process::id()) {
        return Err(tr("That is mach itself.").into());
    }
    // SAFETY: pidfd_open takes only two integers.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, k.pid, 0) };
    if fd < 0 {
        return Err(os_error(io::Error::last_os_error()));
    }
    // SAFETY: the kernel just handed out fd, nothing else holds it.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    // Read raw bytes: comm is not guaranteed to be UTF-8.
    let stat = std::fs::read(format!("/proc/{}/stat", k.pid)).map_err(|_| tr(ENDED))?;
    let st = parse_pid_stat(&String::from_utf8_lossy(&stat)).ok_or_else(|| tr(ENDED).to_owned())?;
    if st.start != k.start || exited(&fd) {
        return Err(tr(ENDED).into());
    }
    if is_kernel_thread(k.pid, st.ppid) {
        return Err(tr("This is a Linux kernel thread, it cannot be controlled.").into());
    }
    Ok(fd)
}

/// A readable pidfd means the process has exited (even if it is still a zombie).
fn exited(fd: &OwnedFd) -> bool {
    let mut p = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: one valid element, timeout 0.
    unsafe { libc::poll(&mut p, 1, 0) > 0 }
}

fn os_error(e: io::Error) -> String {
    match e.raw_os_error() {
        // EINVAL: the PID is now a secondary thread, so the old process is gone.
        Some(libc::ESRCH | libc::EINVAL) => tr(ENDED).into(),
        Some(libc::EPERM) => tr(NOT_YOURS).into(),
        _ => trf("System error: {e}", &[("e", &e)]),
    }
}

fn signal(k: ProcKey, s: Sig) -> Result<(), String> {
    let fd = target(k)?;
    let sig = match s {
        Sig::Term => libc::SIGTERM,
        Sig::Kill => libc::SIGKILL,
        Sig::Stop => libc::SIGSTOP,
        Sig::Cont => libc::SIGCONT,
    };
    let info = std::ptr::null::<libc::siginfo_t>();
    // SAFETY: fd is still alive, a null siginfo is valid.
    let r = unsafe { libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), sig, info, 0) };
    if r == 0 { Ok(()) } else { Err(os_error(io::Error::last_os_error())) }
}

fn nice_of(pid: Pid, tid: Pid) -> Option<i32> {
    let stat = std::fs::read(format!("/proc/{pid}/task/{tid}/stat")).ok()?;
    parse_pid_stat(&String::from_utf8_lossy(&stat)).map(|s| s.nice.into())
}

fn renice(k: ProcKey, nice: i8) -> Result<(), String> {
    // target() just polled the pidfd. setpriority only takes a PID, so a very narrow gap remains between the two.
    let _fd = target(k)?;
    let was = nice_of(k.pid, k.pid).ok_or_else(|| tr(ENDED).to_owned())?;
    // SAFETY: takes only integers.
    let set = |tid: Pid, n: i32| unsafe { libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, n) };
    if set(k.pid, nice.into()) == 0 {
        // Linux keeps nice per thread. Move the other threads by the same amount so the ranking the app set up
        // survives. Threads born later inherit it, so only a thread born while we are walking the list is missed.
        let tasks = std::fs::read_dir(format!("/proc/{}/task", k.pid)).into_iter().flatten().flatten();
        for tid in tasks.filter_map(|t| t.file_name().to_str()?.parse().ok()).filter(|t| *t != k.pid) {
            if let Some(n) = nice_of(k.pid, tid) {
                set(tid, (n + i32::from(nice) - was).clamp(-20, 19));
            }
        }
        return Ok(());
    }
    let e = io::Error::last_os_error();
    // EACCES from setpriority means lowering nice beyond what RLIMIT_NICE allows.
    match e.raw_os_error() {
        Some(libc::EACCES) => Err(tr("Lowering nice (raising priority) needs root.").into()),
        _ => Err(os_error(e)),
    }
}

// ---- App ----

#[derive(Debug, PartialEq)]
struct Plan<'a> {
    verb: &'static str,
    units: Vec<&'a str>,
    /// Only for set-property.
    prop: Option<String>,
}

/// The CPUs to confine the app to, each on its own physical core so that "2 cores" really is 200%. Efficiency
/// cores come first. Rotated by app key so that two limited apps do not trample the same core.
fn pick(root: &Path, key: &str, n: usize, allowed: impl Fn(usize) -> bool) -> Vec<usize> {
    let list = |p: &str| -> Vec<usize> {
        let text = std::fs::read_to_string(root.join(p)).unwrap_or_default();
        parse_ranges(&text).into_iter().flat_map(|(a, b)| a..=b).collect()
    };
    let mut online = list("sys/devices/system/cpu/online");
    online.retain(|c| allowed(*c));
    let mut from = list("sys/devices/cpu_atom/cpus");
    from.retain(|c| online.contains(c));
    if from.len() < n {
        from.clone_from(&online);
        from.retain(|c| {
            list(&format!("sys/devices/system/cpu/cpu{c}/topology/thread_siblings_list")).first().is_none_or(|f| f == c)
        });
    }
    if from.len() < n {
        from = online;
    }
    if !from.is_empty() {
        let mut h = DefaultHasher::new();
        key.hash(&mut h);
        let by = h.finish() as usize % from.len();
        from.rotate_left(by);
    }
    from.truncate(n);
    from
}

/// Every process in the cgroup and its child cgroups. The kernel writes 0 for a process outside this pid
/// namespace, and to `sched_setaffinity` 0 means `mach` itself.
fn members(dir: &Path, out: &mut Vec<Pid>) {
    let text = std::fs::read_to_string(dir.join("cgroup.procs")).unwrap_or_default();
    out.extend(text.lines().filter_map(|l| l.parse::<Pid>().ok()).filter(|p| *p > 1));
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            members(&e.path(), out);
        }
    }
}

/// Confine every thread of the app to `cores` CPUs; None gives back the whole machine. Threads born later inherit
/// from their parent thread.
fn pin(app: &App, cores: Option<usize>) -> Result<(), String> {
    let system = |e: io::Error| trf("System error: {e}", &[("e", &e)]);
    // PID 1 carries the machine default, isolated CPUs already excluded. If it cannot be read (more than 1024 CPUs),
    // do nothing.
    let machine = cpu_set(1).ok_or_else(|| system(io::Error::last_os_error()))?;
    let all = affinity(1);
    let want = cores.map_or(machine, |n| {
        // SAFETY: an all-zero cpu_set_t is valid, the index is always below CPU_SETSIZE.
        let ok = |c| c < libc::CPU_SETSIZE as usize && unsafe { libc::CPU_ISSET(c, &machine) };
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        pick(Path::new("/"), &app.key, n, ok).into_iter().for_each(|c| unsafe { libc::CPU_SET(c, &mut set) });
        set
    });
    // Removing the limit only touches limited processes: if the app pinned a few threads itself, leave them alone.
    let mut held = HashSet::new();
    let (mut found, mut error) = (false, None);
    // A thread born during the walk may carry the old value: walk again until nothing changes.
    for _ in 0..20 {
        let mut moved = false;
        let mut pids = Vec::new();
        for u in app.units.iter() {
            members(&Path::new("/sys/fs/cgroup").join(u.cg.trim_start_matches('/')), &mut pids);
        }
        found |= !pids.is_empty();
        for pid in pids {
            if cores.is_none() && affinity(pid) >= all && !held.contains(&pid) {
                continue;
            }
            held.insert(pid);
            let tasks = std::fs::read_dir(format!("/proc/{pid}/task")).into_iter().flatten().flatten();
            for tid in tasks.filter_map(|t| t.file_name().to_str()?.parse::<Pid>().ok()) {
                let Some(before) = cpu_set(tid) else { continue };
                // SAFETY: `want` lives for the whole call, the size matches.
                if unsafe { libc::sched_setaffinity(tid, size_of_val(&want), &want) } == 0 {
                    // SAFETY: only reads the two sets just fetched.
                    moved |= cpu_set(tid).is_some_and(|now| !unsafe { libc::CPU_EQUAL(&now, &before) });
                    continue;
                }
                match io::Error::last_os_error() {
                    e if e.raw_os_error() == Some(libc::ESRCH) => {}
                    e if e.raw_os_error() == Some(libc::EPERM) => error = Some(tr(NOT_YOURS).to_owned()),
                    e => error = Some(system(e)),
                }
            }
        }
        if !moved {
            break;
        }
    }
    match error {
        Some(e) => Err(e),
        None if !found => Err(tr(ENDED).into()),
        None => Ok(()),
    }
}

fn own_cgroup() -> Option<String> {
    let text = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    text.lines().find_map(|l| l.strip_prefix("0::")).map(str::to_string)
}

/// Check everything before any command runs: one disallowed unit drops the whole action.
fn plan<'a>(a: &'a Action, own_cg: Option<&str>, uid: u32, ncpu: u32) -> Result<Plan<'a>, String> {
    let (app, verb, prop) = match a {
        Action::Quota(app, q) => {
            let max = ncpu.saturating_mul(100);
            let value = match q {
                None => String::new(),
                Some(q) if (1..=max).contains(q) => format!("{q}%"),
                Some(_) => return Err(trf("CPU limit must be between 1% and {max}%.", &[("max", &max)])),
            };
            (app, "set-property", Some(format!("CPUQuota={value}")))
        }
        // This command only clears an existing percentage; `pin` sets the core count.
        Action::Cores(app, _) => (app, "set-property", Some("CPUQuota=".into())),
        Action::Freeze(app, on) => (app, if *on { "freeze" } else { "thaw" }, None),
        Action::End(app) => (app, "stop", None),
        Action::Signal(..) | Action::Renice(..) => return Err(tr("Not an app action.").into()),
    };
    let own_cg = own_cg.ok_or_else(|| tr("Cannot tell which cgroup mach runs in, so nothing was done.").to_owned())?;
    if app.units.is_empty() {
        return Err(tr("This app has no systemd unit to control.").into());
    }
    // An app can merge the units of several ids, and only the shared key is left here: the guard level computed while
    // collecting still has to be honoured. Removing a limit is harmless, and mach opened in a limited terminal must
    // still be able to lift it for itself.
    let release = matches!(a, Action::Quota(_, None));
    let reason = |g| reason(g).filter(|_| !(release && g == Guard::Own));
    if let Some(r) = reason(app.guard) {
        return Err(format!("{} ({}).", tr(r), app.name));
    }
    let mut units = Vec::with_capacity(app.units.len());
    for u in app.units.iter() {
        if let Some(r) = reason(apps::guard(&app.key, u, own_cg, uid)) {
            return Err(format!("{} ({}).", tr(r), u.name));
        }
        if !valid_unit(&u.name, &u.cg) {
            return Err(trf("Invalid unit name ({name}).", &[("name", &u.name)]));
        }
        units.push(&*u.name);
    }
    Ok(Plan { verb, units, prop })
}

/// Why limiting, freezing and ending are not allowed. Returns the key, the display site calls `tr`.
pub fn reason(g: Guard) -> Option<&'static str> {
    match g {
        Guard::Free => None,
        Guard::Own => Some(key("mach is running here")),
        Guard::Session => Some(key("Part of your desktop session, touching it may kill your screen")),
        Guard::NoPerm => Some(key("Needs root")),
    }
}

/// guard examines `cg` while systemctl takes `name`, so the two must match. systemctl appends `.service` to a name
/// without a suffix, and reads `*?[` as a pattern: both point at a different unit from the one that was checked.
fn valid_unit(name: &str, cg: &str) -> bool {
    cg.rsplit('/').next() == Some(name)
        && [".service", ".scope", ".slice"].iter().any(|s| name.ends_with(s))
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b":-_.\\@".contains(&b))
}

#[derive(Debug)]
struct Failure {
    code: Option<i32>,
    timed_out: bool,
    msg: String,
}

fn execute(ctl: &[&str], p: &Plan, limit: Duration) -> Result<(), String> {
    if p.verb == "stop" {
        // Stopping a frozen unit can hang until the timeout. The `frozen` reading can be up to 5 seconds old, so always
        // unfreeze first. A failure here does not matter: the result of stop is what needs reporting.
        let _ = execute(ctl, &Plan { verb: "thaw", units: p.units.clone(), prop: None }, limit);
    }
    let one = |units: &[&str]| {
        let mut args = vec![p.verb];
        if p.prop.is_some() {
            args.push("--runtime");
        }
        args.push("--");
        args.extend_from_slice(units);
        args.extend(p.prop.as_deref());
        match call(ctl, &args, limit) {
            // Code 5: the unit is gone, which for stop means the job is done.
            Err(f) if p.verb == "stop" && f.code == Some(5) && units.len() == 1 => Ok(()),
            r => r,
        }
    };
    let total = p.units.len();
    // set-property takes only one unit, the other verbs go in one command.
    if p.prop.is_none() && total > 1 {
        match one(&p.units) {
            Ok(()) => return Ok(()),
            Err(f) if f.timed_out => return Err(units_failed(total, total, &f.msg)),
            // systemctl may stop at the first failing unit: run them again one by one to finish the rest and count.
            Err(_) => {}
        }
    }
    // ponytail: runs sequentially, a hung systemd costs up to 5 seconds per unit. Run in parallel when someone hits it.
    let failed: Vec<String> =
        p.units.iter().filter_map(|u| one(&[u]).err().map(|f| format!("{u}: {}", f.msg))).collect();
    match failed.first() {
        None => Ok(()),
        Some(first) => Err(units_failed(failed.len(), total, first)),
    }
}

fn units_failed(n: usize, total: usize, error: &str) -> String {
    trf("{n}/{total} units failed: {error}", &[("n", &n), ("total", &total), ("error", &error)])
}

/// Run `ctl args…`, without a shell. stderr goes to a memfd instead of a pipe: it never fills up and does not
/// need to be read concurrently.
fn call(ctl: &[&str], args: &[&str], limit: Duration) -> Result<(), Failure> {
    let fail = |msg: String| Failure { code: None, timed_out: false, msg };
    let io_fail = |e: io::Error| fail(trf("could not run systemctl: {e}", &[("e", &e)]));
    let (bin, pre) = ctl.split_first().ok_or_else(|| fail(tr("missing command").into()))?;
    let mut err = memfd().map_err(io_fail)?;
    let mut child = Command::new(bin)
        .args(pre)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(err.try_clone().map_err(io_fail)?)
        .spawn()
        .map_err(io_fail)?;
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if start.elapsed() < limit => std::thread::sleep(Duration::from_millis(10)),
            r => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(match r {
                    Err(e) => io_fail(e),
                    Ok(_) => Failure {
                        code: None,
                        timed_out: true,
                        msg: trf(
                            "timed out after {s} seconds, systemd may still be working on it",
                            &[("s", &limit.as_secs_f32())],
                        ),
                    },
                });
            }
        }
    };
    if status.success() {
        return Ok(());
    }
    let mut buf = Vec::new();
    // If reading the error fails there is still the exit code to report.
    let _ = err.rewind().and_then(|()| err.take(4096).read_to_end(&mut buf));
    let text = String::from_utf8_lossy(&buf);
    let msg = text.lines().map(str::trim).find(|l| !l.is_empty()).map_or_else(|| status.to_string(), str::to_string);
    Err(Failure { code: status.code(), timed_out: false, msg })
}

fn memfd() -> io::Result<File> {
    // SAFETY: the name is a static C string.
    let fd = unsafe { libc::memfd_create(c"mach-stderr".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd was just handed out, nothing else holds it.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Unit;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::path::PathBuf;
    use std::process::Child;
    use std::sync::Arc;

    // ---- Process: signals go only to child processes spawned by the tests ----

    /// A `sleep 300` child, killed and waited for even when an assert fails.
    struct Kid(Child);
    impl Drop for Kid {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    impl Kid {
        fn new() -> Self {
            Kid(Command::new("sleep").arg("300").spawn().expect("start sleep"))
        }
        fn pid(&self) -> Pid {
            self.0.id() as Pid
        }
        /// The fields after the last ')': [0] state, [16] nice, [19] starttime.
        fn stat(&self) -> Vec<String> {
            let s = std::fs::read_to_string(format!("/proc/{}/stat", self.pid())).expect("read stat");
            s.rsplit_once(')').expect("has )").1.split_whitespace().map(String::from).collect()
        }
        fn key(&self) -> ProcKey {
            ProcKey { pid: self.pid(), start: self.stat()[19].parse().expect("starttime") }
        }
    }

    fn until(what: &str, mut f: impl FnMut() -> bool) {
        let start = Instant::now();
        while !f() {
            assert!(start.elapsed() < Duration::from_secs(5), "timed out waiting for: {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn sig(k: ProcKey, s: Sig) -> Result<(), String> {
        run(&Action::Signal(k, s))
    }

    #[test]
    fn kernel_threads_and_errno() {
        assert!(is_kernel_thread(2, 0));
        assert!(is_kernel_thread(77, 2));
        assert!(!is_kernel_thread(77, 1));
        let msg = |n| os_error(io::Error::from_raw_os_error(n));
        assert_eq!(msg(libc::EPERM), NOT_YOURS);
        assert_eq!(msg(libc::ESRCH), ENDED);
    }

    #[test]
    fn refuses_init_and_self() {
        // Only CONT: if the refusal rule is broken it is still harmless.
        let err = sig(ProcKey { pid: 1, start: 0 }, Sig::Cont).unwrap_err();
        assert!(err.contains("root process"), "{err}");
        assert!(sig(ProcKey { pid: 0, start: 0 }, Sig::Cont).is_err());
        assert!(sig(ProcKey { pid: -1, start: 0 }, Sig::Cont).is_err());
        let me = ProcKey { pid: std::process::id() as Pid, start: 0 };
        assert_eq!(sig(me, Sig::Cont).unwrap_err(), "That is mach itself.");
    }

    #[test]
    fn wrong_start_leaves_child_alone() {
        let mut kid = Kid::new();
        let mut k = kid.key();
        k.start += 1;
        assert_eq!(sig(k, Sig::Kill).unwrap_err(), ENDED);
        assert_eq!(run(&Action::Renice(k, 10)).unwrap_err(), ENDED);
        std::thread::sleep(Duration::from_millis(50));
        assert!(kid.0.try_wait().expect("try_wait").is_none());
        assert_ne!(kid.stat()[16], "10");
    }

    #[test]
    fn term_and_kill() {
        for (s, n) in [(Sig::Term, libc::SIGTERM), (Sig::Kill, libc::SIGKILL)] {
            let mut kid = Kid::new();
            let k = kid.key();
            sig(k, s).expect("sent");
            // A zombie also counts as ended.
            until("zombie", || kid.stat()[0] == "Z");
            assert_eq!(sig(k, s).unwrap_err(), ENDED);
            assert_eq!(kid.0.wait().expect("wait").signal(), Some(n));
            assert_eq!(sig(k, s).unwrap_err(), ENDED);
        }
    }

    #[test]
    fn stop_and_cont() {
        let kid = Kid::new();
        sig(kid.key(), Sig::Stop).expect("STOP");
        until("T", || kid.stat()[0] == "T");
        sig(kid.key(), Sig::Cont).expect("CONT");
        until("left T", || kid.stat()[0] != "T");
    }

    #[test]
    fn renice_up_then_down_without_rlimit() {
        let kid = Kid::new();
        run(&Action::Renice(kid.key(), 5)).expect("nice 5");
        assert_eq!(kid.stat()[16], "5");
        // A machine with RLIMIT_NICE=31 lets a normal user go down to -11. Force the child to 0 so the test is
        // deterministic.
        let none = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: pointer to a local variable, the old value is not fetched.
        let r = unsafe { libc::prlimit(kid.pid(), libc::RLIMIT_NICE, &none, std::ptr::null_mut()) };
        assert_eq!(r, 0);
        // SAFETY: read only.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let err = run(&Action::Renice(kid.key(), -5)).unwrap_err();
        assert!(err.contains("root"), "{err}");
        assert_eq!(kid.stat()[16], "5");
    }

    /// Not a test: a multithreaded child process for the test below, with one thread setting its own nice to 3.
    #[test]
    #[ignore]
    fn helper_threads() {
        if std::env::var_os("MACH_TEST_CHILD").is_some() {
            // SAFETY: 0 is this very thread.
            unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 3) };
            std::thread::sleep(Duration::from_secs(300));
        }
    }

    /// A test cannot renice itself. Reuse the test binary as the child process: `ananicy` has its own rule for python3.
    #[test]
    fn renice_moves_every_thread_by_the_same_step() {
        let kid = Command::new(std::env::current_exe().expect("exe"))
            .args(["--exact", "act::tests::helper_threads", "--ignored", "--test-threads", "2"])
            .env("MACH_TEST_CHILD", "1")
            .stdout(Stdio::null())
            .spawn()
            .expect("start a child process");
        let kid = Kid(kid);
        let nices = || {
            let tasks = std::fs::read_dir(format!("/proc/{}/task", kid.pid())).into_iter().flatten().flatten();
            let nice = |t: std::fs::DirEntry| nice_of(kid.pid(), t.file_name().to_str()?.parse().ok()?);
            tasks.filter_map(nice).collect::<HashSet<_>>()
        };
        let base = nice_of(kid.pid(), kid.pid()).expect("main thread");
        until("one thread at nice 3", || nices() == HashSet::from([base, 3]));
        run(&Action::Renice(kid.key(), 5)).expect("nice 5");
        assert_eq!(nices(), HashSet::from([5, 8 - base]));
        run(&Action::Renice(kid.key(), 18)).expect("nice 18");
        assert_eq!(nices(), HashSet::from([18, 19]), "stops at the ceiling of 19");
    }

    #[test]
    fn comm_with_paren() {
        let dir = Tmp::new("comm");
        let link = dir.0.join("a) S 2 (b");
        std::os::unix::fs::symlink("/usr/bin/sleep", &link).expect("symlink");
        let mut kid = Kid(Command::new(&link).arg0("sleep").arg("300").spawn().expect("start"));
        // vfork returns to the parent before exec gets to set comm, so we have to wait.
        let path = format!("/proc/{}/comm", kid.pid());
        until("comm with parentheses", || std::fs::read_to_string(&path).is_ok_and(|c| c == "a) S 2 (b\n"));
        sig(kid.key(), Sig::Term).expect("TERM");
        assert_eq!(kid.0.wait().expect("wait").signal(), Some(libc::SIGTERM));
    }

    // ---- App: checking and running are separate, refusal tests never reach the real systemctl ----

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Self {
            let d = std::env::temp_dir().join(format!("mach-act-{tag}-{}", std::process::id()));
            std::fs::create_dir_all(&d).expect("temp dir");
            Tmp(d)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const BASE: &str = "/user.slice/user-1000.slice/user@1000.service";

    fn unit(cg: &str) -> Unit {
        Unit { name: Arc::from(cg.rsplit('/').next().expect("name")), cg: Arc::from(cg) }
    }

    fn app(key: &str, cgs: &[&str]) -> App {
        App { key: key.into(), units: cgs.iter().map(|c| unit(c)).collect(), ..App::default() }
    }

    fn free(names: &[&str]) -> App {
        let cgs: Vec<String> = names.iter().map(|n| format!("{BASE}/app.slice/{n}")).collect();
        app("app:x", &cgs.iter().map(String::as_str).collect::<Vec<_>>())
    }

    const OWN: &str = "/user.slice/user-1000.slice/user@1000.service/app.slice/own.scope";

    fn refused(a: App, own: Option<&str>) -> Vec<String> {
        [Action::Quota(a.clone(), Some(50)), Action::Freeze(a.clone(), true), Action::End(a)]
            .iter()
            .map(|a| plan(a, own, 1000, 4).expect_err("must refuse"))
            .collect()
    }

    #[test]
    fn plan_refuses() {
        let kwin = format!("{BASE}/session.slice/plasma-kwin_wayland.service");
        for e in refused(app("svc:plasma-kwin_wayland", &[&kwin]), Some(OWN)) {
            assert!(e.starts_with("Part of your desktop session"), "{e}");
        }
        // One bad unit mixed into a good app: drop the whole action.
        let good = format!("{BASE}/app.slice/good.scope");
        for e in refused(app("app:x", &[&good, &kwin]), Some(OWN)) {
            assert!(e.contains("plasma-kwin_wayland"), "{e}");
        }
        for e in refused(app("app:x", &[&good, OWN]), Some(OWN)) {
            assert!(e.starts_with("mach is running here"), "{e}");
        }
        for e in refused(app("sys:x", &["/system.slice/x.service"]), Some(OWN)) {
            assert!(e.starts_with("Needs root"), "{e}");
        }
        refused(app("app:x", &[&good]), None);
        refused(app("other", &[]), Some(OWN));
        // A name that does not match the cgroup, lacks a suffix, or is a glob pattern.
        let mut liar = app("app:x", &[&good]);
        liar.units = Arc::from([Unit { name: "plasma-kwin_wayland.service".into(), cg: good.as_str().into() }]);
        refused(liar, Some(OWN));
        refused(free(&["foo"]), Some(OWN));
        refused(free(&["*.service"]), Some(OWN));
    }

    #[test]
    fn plan_refuses_the_cgroup_running_this_test() {
        let own = own_cgroup().expect("cgroup of the test");
        // SAFETY: read only.
        let uid = unsafe { libc::getuid() };
        let a = Action::Freeze(app("app:x", &[&own]), true);
        let e = plan(&a, Some(&own), uid, 4).expect_err("must refuse");
        assert!(e.starts_with("mach is running here"), "{e}");
    }

    #[test]
    fn plan_quota_range_and_verbs() {
        let a = free(&[r"a\x2db.scope"]);
        for bad in [0, 401] {
            let e = plan(&Action::Quota(a.clone(), Some(bad)), Some(OWN), 1000, 4).expect_err("out of range");
            assert!(e.contains("400%"), "{e}");
        }
        let prop = |q| plan(&Action::Quota(a.clone(), q), Some(OWN), 1000, 4).map(|p| p.prop);
        assert_eq!(prop(Some(1)), Ok(Some("CPUQuota=1%".into())));
        assert_eq!(prop(Some(400)), Ok(Some("CPUQuota=400%".into())));
        assert_eq!(prop(None), Ok(Some("CPUQuota=".into())));
        let thaw = Action::Freeze(a, false);
        let p = plan(&thaw, Some(OWN), 1000, 4).expect("ok");
        assert_eq!((p.verb, p.units, p.prop), ("thaw", vec![r"a\x2db.scope"], None));
    }

    /// Fake systemctl: writes one line per call to `log`, then runs `body`.
    fn fake(tag: &str, body: &str) -> (Tmp, String, PathBuf) {
        let d = Tmp::new(tag);
        let (sh, log) = (d.0.join("ctl.sh"), d.0.join("log"));
        std::fs::write(&sh, format!("echo \"$*\" >> {}\n{body}\n", log.display())).expect("write the script");
        let sh = sh.to_str().expect("utf-8").to_string();
        (d, sh, log)
    }

    #[test]
    fn exec_order_batching_and_partial_failure() {
        // Unit b.scope always fails, gone.scope no longer exists.
        let body = "case \"$*\" in *b.scope*) echo 'it broke' >&2; echo line two >&2; exit 1;; \
                    *gone.scope*) echo 'not loaded' >&2; exit 5;; esac";
        let (_d, sh, log) = fake("exec", body);
        let ctl = ["/bin/sh", sh.as_str()];
        let go = |verb, units: &[&str], prop: Option<&str>| {
            let _ = std::fs::remove_file(&log);
            let p = Plan { verb, units: units.to_vec(), prop: prop.map(String::from) };
            let r = execute(&ctl, &p, TIMEOUT);
            (r, std::fs::read_to_string(&log).unwrap_or_default())
        };

        let (r, l) = go("set-property", &["a.scope", "c.scope"], Some("CPUQuota=50%"));
        assert_eq!(r, Ok(()));
        assert_eq!(
            l,
            "set-property --runtime -- a.scope CPUQuota=50%\nset-property --runtime -- c.scope CPUQuota=50%\n"
        );

        let (r, l) = go("freeze", &["a.scope", "c.scope"], None);
        assert_eq!((r, l.as_str()), (Ok(()), "freeze -- a.scope c.scope\n"));

        let (r, l) = go("freeze", &["a.scope", "b.scope", "c.scope"], None);
        assert_eq!(r, Err("1/3 units failed: b.scope: it broke".into()));
        assert_eq!(l, "freeze -- a.scope b.scope c.scope\nfreeze -- a.scope\nfreeze -- b.scope\nfreeze -- c.scope\n");

        let (r, l) = go("stop", &["a.scope", "c.scope"], None);
        assert_eq!((r, l.as_str()), (Ok(()), "thaw -- a.scope c.scope\nstop -- a.scope c.scope\n"));

        // A vanished unit is not an error for "End", but it is for freeze.
        assert_eq!(go("stop", &["a.scope", "gone.scope"], None).0, Ok(()));
        assert!(go("freeze", &["gone.scope"], None).0.is_err());
    }

    #[test]
    fn call_timeout_and_stderr_flood() {
        let t = Instant::now();
        let f = call(&["sleep"], &["30"], Duration::from_millis(200)).expect_err("deadline passed");
        assert!(f.timed_out && f.msg.starts_with("timed out"), "{}", f.msg);
        assert!(t.elapsed() < Duration::from_secs(3));
        // 1 MiB of stderr is many times larger than a pipe buffer.
        let flood = "echo first >&2; head -c 1048576 /dev/zero >&2; exit 3";
        let f = call(&["sh", "-c"], &[flood], TIMEOUT).expect_err("error");
        assert_eq!((f.code, f.timed_out, f.msg.as_str()), (Some(3), false, "first"));
        // Even without stderr there has to be something to read.
        assert!(!call(&["false"], &[], TIMEOUT).expect_err("error").msg.is_empty());
    }

    #[test]
    fn pick_uses_separate_physical_cores() {
        let t = std::env::temp_dir().join(format!("mach-pick-{}", std::process::id()));
        let put = |p: &str, text: &str| {
            let p = t.join(p);
            std::fs::create_dir_all(p.parent().expect("has a parent")).expect("create dir");
            std::fs::write(p, text).expect("write the file");
        };
        // Four P cores with two threads each (0-7), two E cores (8-9); CPU 9 is offline.
        put("sys/devices/system/cpu/online", "0-8\n");
        for c in 0..8 {
            put(
                &format!("sys/devices/system/cpu/cpu{c}/topology/thread_siblings_list"),
                &format!("{}-{}\n", c & !1, c | 1),
            );
        }
        put("sys/devices/cpu_atom/cpus", "8-9\n");
        let sorted = |key: &str, n| {
            let mut v = pick(&t, key, n, |_| true);
            v.sort_unstable();
            v
        };
        for key in ["a", "b", "c"] {
            assert_eq!(sorted(key, 1), [8], "an online E core");
            assert_eq!(sorted(key, 5), [0, 2, 4, 6, 8], "one thread per physical core");
            assert_eq!(sorted(key, 9).len(), 9);
            assert_eq!(
                pick(&t, key, 2, |_| true),
                pick(&t, key, 2, |_| true),
                "pressing again must land in the same place"
            );
        }
        // Many apps must not all pile onto one core.
        let firsts: HashSet<_> = (0..40).map(|i| pick(&t, &format!("app{i}"), 2, |_| true)[0]).collect();
        assert!(firsts.len() >= 4, "{firsts:?}");
        // When nothing can be read, do not pick at random.
        assert!(pick(&t.join("missing"), "a", 1, |_| true).is_empty());
        // Isolated CPUs (isolcpus) are left alone.
        assert_eq!(pick(&t, "a", 1, |c| c < 2), [0]);
        std::fs::remove_dir_all(&t).expect("cleanup");
    }

    #[test]
    fn members_skips_pid_zero_and_walks_down() {
        let t = std::env::temp_dir().join(format!("mach-members-{}", std::process::id()));
        std::fs::create_dir_all(t.join("child/leaf")).expect("create dir");
        std::fs::write(t.join("cgroup.procs"), "0\n1\n42\n").expect("write");
        std::fs::write(t.join("child/leaf/cgroup.procs"), "43\n").expect("write");
        let mut out = Vec::new();
        members(&t, &mut out);
        assert_eq!(out, [42, 43]);
        std::fs::remove_dir_all(&t).expect("cleanup");
    }

    // ---- Needs the user's systemd session: cargo test -- --ignored act_unit ----

    /// A temporary scope running `sleep 300`. Drop cleans up even when an assert fails.
    struct Scope {
        kid: Kid,
        name: String,
        cg: String,
    }

    impl Scope {
        fn new(tag: &str) -> Self {
            Self::running(tag, &["sleep", "300"])
        }
        fn running(tag: &str, cmd: &[&str]) -> Self {
            // Keep \x2d verbatim to exercise passing a name with escape characters.
            let stem = format!(r"mach\x2dtest\x2d{}\x2d{tag}", std::process::id());
            let kid = Command::new("systemd-run")
                .args(["--user", "--scope", "-q", "--unit", &stem])
                .args(cmd)
                .spawn()
                .expect("systemd-run");
            let mut s = Scope { kid: Kid(kid), name: format!("{stem}.scope"), cg: String::new() };
            let path = format!("/proc/{}/cgroup", s.kid.pid());
            until("entered the scope", || {
                let t = std::fs::read_to_string(&path).unwrap_or_default();
                s.cg = t.lines().find_map(|l| l.strip_prefix("0::")).unwrap_or_default().to_string();
                s.cg.ends_with(&s.name)
            });
            s
        }
        fn app(&self) -> App {
            let id = apps::classify(&self.cg, self.kid.pid(), std::process::id() as Pid);
            let u = id.unit.expect("unit");
            assert_eq!(&*u.name, self.name);
            App { key: id.key.into(), units: Arc::from([u]), ..App::default() }
        }
        fn file(&self, f: &str) -> String {
            std::fs::read_to_string(format!("/sys/fs/cgroup{}/{f}", self.cg)).unwrap_or_default()
        }
        fn usage_usec(&self) -> u64 {
            let stat = self.file("cpu.stat");
            stat.lines().find_map(|l| l.strip_prefix("usage_usec ")?.parse().ok()).expect("usage_usec")
        }
        fn frozen(&self) -> bool {
            self.file("cgroup.events").lines().any(|l| l == "frozen 1")
        }
        fn loaded(&self) -> bool {
            let o = Command::new("systemctl")
                .args(["--user", "show", "-p", "ActiveState", "--value", "--", &self.name])
                .output()
                .expect("systemctl show");
            String::from_utf8_lossy(&o.stdout).trim() != "inactive"
        }
    }

    impl Drop for Scope {
        fn drop(&mut self) {
            for verb in ["thaw", "stop", "reset-failed"] {
                let _ =
                    Command::new("systemctl").args(["--user", verb, "--", &self.name]).stderr(Stdio::null()).status();
            }
        }
    }

    #[test]
    #[ignore]
    fn act_unit_quota_freeze_end() {
        let mut s = Scope::new("one");
        let a = s.app();

        run(&Action::Quota(a.clone(), Some(50))).expect("limit 50%");
        // 50% of a 100 ms period.
        until("cpu.max 50%", || s.file("cpu.max").trim() == "50000 100000");
        run(&Action::Quota(a.clone(), None)).expect("remove limit");
        until("cpu.max max", || s.file("cpu.max").starts_with("max "));

        run(&Action::Freeze(a.clone(), true)).expect("freeze");
        until("frozen 1", || s.frozen());
        run(&Action::Freeze(a.clone(), false)).expect("unfreeze");
        until("frozen 0", || !s.frozen());

        // An old snapshot says it is not frozen while it actually is.
        run(&Action::Freeze(a.clone(), true)).expect("freeze again");
        let t = Instant::now();
        run(&Action::End(a.clone())).expect("end");
        assert!(t.elapsed() < Duration::from_secs(3), "stop hung: {:?}", t.elapsed());
        until("sleep died", || s.kid.0.try_wait().expect("try_wait").is_some());
        until("unit gone", || !s.loaded());
        // End once more: a unit that no longer exists is not an error.
        assert_eq!(run(&Action::End(a)), Ok(()));
    }

    /// A real effect, not just a written number: a busy loop in a temporary scope, CPU measured over 3 seconds.
    #[test]
    #[ignore]
    fn act_unit_quota_and_freeze_really_hold() {
        let s = Scope::running("cpu", &["sh", "-c", "while :; do :; done"]);
        let a = s.app();
        run(&Action::Quota(a.clone(), Some(50))).expect("limit 50%");
        until("cpu.max 50%", || s.file("cpu.max").trim() == "50000 100000");
        std::thread::sleep(Duration::from_millis(300));
        let (from, t) = (s.usage_usec(), Instant::now());
        std::thread::sleep(Duration::from_secs(3));
        let cpu = (s.usage_usec() - from) as f64 / t.elapsed().as_micros() as f64 * 100.0;
        let scx = std::fs::read_to_string("/sys/kernel/sched_ext/state").unwrap_or_default();
        println!("CPUQuota=50%: measured {cpu:.0}% of one core, sched_ext {}", scx.trim());
        if scx.trim() != "enabled" {
            assert!(cpu < 65.0, "the limit has no effect: {cpu:.0}%");
        }
        assert!(cpu > 10.0, "the loop is not running, the measurement is meaningless");

        run(&Action::Freeze(a.clone(), true)).expect("freeze");
        until("frozen 1", || s.frozen());
        let from = s.usage_usec();
        std::thread::sleep(Duration::from_secs(1));
        assert_eq!(s.usage_usec(), from, "a frozen scope still uses CPU");
        run(&Action::End(a)).expect("end");
    }

    /// A limit by core count must hold even when the scheduler ignores `cpu.max`, and removing it must give everything
    /// back.
    #[test]
    #[ignore]
    fn act_unit_cores_really_hold() {
        // Four busy loops, plus a shell that keeps spawning new processes.
        let script = "for i in 1 2 3 4; do (while :; do :; done) & done; while :; do sleep 0.01; done";
        let s = Scope::running("cores", &["sh", "-c", script]);
        let mut a = s.app();
        std::thread::sleep(Duration::from_millis(300));
        let all = affinity(1);
        let sets = || {
            let mut pids = Vec::new();
            members(&Path::new("/sys/fs/cgroup").join(s.cg.trim_start_matches('/')), &mut pids);
            pids.into_iter().map(affinity).filter(|n| *n > 0).collect::<Vec<_>>()
        };
        let load = || {
            let (from, t) = (s.usage_usec(), Instant::now());
            std::thread::sleep(Duration::from_secs(2));
            (s.usage_usec() - from) as f64 / t.elapsed().as_micros() as f64 * 100.0
        };
        let free = load();
        assert!(
            free > 250.0,
            "four loops must use more than two cores for the measurement to mean anything: {free:.0}%"
        );
        for n in [2, 1] {
            run(&Action::Cores(a.clone(), n)).expect("limit");
            let cpu = load();
            println!("{n} cores: {cpu:.0}% (before limiting {free:.0}%)");
            assert!(cpu < n as f64 * 100.0 + 8.0 && cpu > n as f64 * 60.0, "{n} cores but using {cpu:.0}%");
            assert!(sets().iter().all(|c| *c == n as u16), "a later process must inherit it: {:?}", sets());
        }
        // The collector reads it back from the machine, not from memory: a reopened mach still sees the limit.
        let mut c = crate::collect::Collector::new(Path::new("/"));
        let snap = c.tick(1e6, 0);
        let seen = snap
            .apps
            .iter()
            .find(|x| x.units.iter().any(|u| *u.name == *s.name))
            .expect("the collector sees the scope");
        assert_eq!(seen.cores, Some(1));

        run(&Action::Quota(a.clone(), None)).expect("remove limit");
        assert!(sets().iter().all(|c| *c == all), "processes still limited: {:?}", sets());
        assert!(load() > 250.0, "still slow after removing the limit");
        run(&Action::End(a.clone())).expect("end");
        until("unit gone", || !s.loaded());
        assert!(run(&Action::Cores(a.clone(), 1)).is_err(), "a gone unit must report an error");
        a.guard = Guard::Session;
        assert!(run(&Action::Cores(a, 1)).expect_err("forbidden").starts_with("Part of your desktop session"));
    }

    /// An app with a zombie that keeps the old affinity: the label must still show. Setting a percentage drops the
    /// core count, and the other way round.
    #[test]
    #[ignore]
    fn act_unit_cores_seen_past_a_zombie() {
        // The shell spawns a child then execs into sleep: nobody waits, so the child stays a zombie forever.
        let x = Scope::running("zombie", &["sh", "-c", "sleep 0.1 & exec sleep 300"]);
        std::thread::sleep(Duration::from_millis(400));
        let mut c = crate::collect::Collector::new(Path::new("/"));
        let mut mono = 1e6;
        let mut look = || {
            mono += 10.0;
            let snap = c.tick(mono, 0);
            let z = snap.procs.iter().any(|p| p.state == b'Z' && p.ppid == x.kid.pid());
            let a = snap.apps.iter().find(|a| a.units.iter().any(|u| *u.name == *x.name)).cloned().expect("app seen");
            (a, z)
        };
        let (a, zombie) = look();
        assert!(zombie, "there must be a zombie for the test to mean anything");
        assert_eq!(a.cores, None);
        run(&Action::Cores(x.app(), 1)).expect("limit");
        assert_eq!(look().0.cores, Some(1));
        run(&Action::Quota(x.app(), Some(50))).expect("switch to a percentage");
        let a = look().0;
        assert_eq!((a.cores, x.file("cpu.max").trim()), (None, "50000 100000"));
        // And the other way round: a core count replaces a percentage.
        run(&Action::Cores(App { quota: Some(50.0), ..x.app() }, 2)).expect("switch to a core count");
        assert_eq!(look().0.cores, Some(2));
        assert!(x.file("cpu.max").starts_with("max "));
        run(&Action::Quota(x.app(), None)).expect("remove limit");
        assert_eq!(look().0.cores, None);
    }

    /// The full cycle as the user clicks it: the collector builds the app from the real machine, the action runs,
    /// then the values read back must change accordingly.
    #[test]
    #[ignore]
    fn act_unit_seen_by_collector() {
        let mut s = Scope::new("cycle");
        let mut c = crate::collect::Collector::new(std::path::Path::new("/"));
        let mut mono = 1e6;
        let mut look = |name: &str| {
            // Seven ticks are sure to cover both a slow tick and the process scan after it.
            let snap = (0..7).map(|_| {
                mono += 1.0;
                c.tick(mono, 0)
            });
            let snap = snap.last().expect("has a tick");
            snap.apps.iter().find(|a| a.units.iter().any(|u| *u.name == *name)).cloned()
        };
        let a = look(&s.name).expect("the collector sees the scope");
        assert_eq!((a.guard, a.n_procs, a.quota, a.frozen, a.units.len()), (Guard::Free, 1, None, false, 1), "{a:?}");
        run(&Action::Quota(a.clone(), Some(50))).expect("limit");
        run(&Action::Freeze(a.clone(), true)).expect("freeze");
        until("frozen 1", || s.frozen());
        let b = look(&s.name).expect("still listed while frozen");
        assert_eq!((b.quota, b.frozen), (Some(50.0), true));
        run(&Action::End(b)).expect("end");
        // Reap the child, otherwise it stays in /proc as a zombie.
        until("sleep died", || s.kid.0.try_wait().expect("try_wait").is_some());
        until("unit gone", || !s.loaded());
        assert!(look(&s.name).is_none(), "an ended app is still listed");
    }

    #[test]
    #[ignore]
    fn act_unit_many_with_one_gone() {
        let (mut x, mut y) = (Scope::new("x"), Scope::new("y"));
        let ghost = format!("{BASE}/app.slice/mach-test-ghost-{}.scope", std::process::id());
        // The ghost unit comes first so it shows if systemctl stops at the first error.
        let mut units = vec![unit(&ghost)];
        // SAFETY: read only.
        let uid = unsafe { libc::getuid() };
        units[0].cg = ghost.replace("1000", &uid.to_string()).into();
        units.extend(x.app().units.iter().cloned());
        units.extend(y.app().units.iter().cloned());
        let a = App { key: "cmd:sleep".into(), units: units.into(), ..App::default() };

        let e = run(&Action::Freeze(a.clone(), true)).expect_err("there is a ghost unit");
        assert!(e.starts_with("1/3 units failed: mach-test-ghost"), "{e}");
        println!("{e}");
        until("both frozen", || x.frozen() && y.frozen());

        let e = run(&Action::Quota(a.clone(), Some(100))).err();
        println!("set-property on a ghost unit: {e:?}");
        until("both at 100%", || [&x, &y].iter().all(|s| s.file("cpu.max").trim() == "100000 100000"));

        run(&Action::End(a)).expect("end the whole app");
        for s in [&mut x, &mut y] {
            until("sleep died", || s.kid.0.try_wait().expect("try_wait").is_some());
        }
    }
}
