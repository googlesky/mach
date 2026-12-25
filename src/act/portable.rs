//! Actions on Windows and macOS. There are no units here: an app is the processes that `portable::members` finds.

use super::{Action, ENDED, Sig};
use crate::i18n::tr;
use crate::model::{App, ProcKey};
use crate::portable::members;

#[cfg(target_os = "macos")]
use macos as os;
#[cfg(windows)]
use windows as os;
#[cfg(windows)]
pub use windows::{is_frozen, open, priority, thaw_all};

/// An error is a sentence for the user, in the language in use.
pub fn run(a: &Action) -> Result<(), String> {
    match a {
        Action::Signal(k, s) => {
            check(*k)?;
            os::signal(*k, *s)
        }
        Action::Renice(k, n) => {
            check(*k)?;
            os::renice(*k, *n)
        }
        Action::Quota(app, None) => each(app, |k| os::pin(k, &app.key, None)),
        Action::Cores(app, n) => each(app, |k| os::pin(k, &app.key, Some(*n))),
        // The interface offers percentages only where `cpu.max` exists.
        Action::Quota(_, Some(_)) => Err(tr(UNSUPPORTED).into()),
        Action::Freeze(app, on) => each(app, |k| os::signal(k, if *on { Sig::Stop } else { Sig::Cont })),
        Action::End(app) => os::end(app),
    }
}

const UNSUPPORTED: &str = crate::i18n::key("This system cannot limit the CPU of an app.");

fn check(k: ProcKey) -> Result<(), String> {
    if k.pid <= 1 {
        return Err(tr("The system's root process is off limits.").into());
    }
    if u32::try_from(k.pid).is_ok_and(|p| p == std::process::id()) {
        return Err(tr("That is mach itself.").into());
    }
    Ok(())
}

/// Does one thing to every process of an app. A process that ended meanwhile is not a failure.
fn each(app: &App, f: impl Fn(ProcKey) -> Result<(), String>) -> Result<(), String> {
    if let Some(why) = super::reason(app.guard) {
        return Err(format!("{} ({}).", tr(why), app.name));
    }
    let (mut found, mut error) = (false, None);
    for k in members(&app.key) {
        if check(k).is_err() {
            continue;
        }
        match f(k) {
            Ok(()) => found = true,
            Err(e) if e == tr(ENDED) => {}
            Err(e) => error = Some(e),
        }
    }
    match error {
        Some(e) => Err(e),
        None if !found => Err(tr(ENDED).into()),
        None => Ok(()),
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use crate::act::NOT_YOURS;
    use crate::i18n::trf;
    use crate::portable::started;
    use std::io;

    fn error() -> String {
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::ESRCH) => tr(ENDED).into(),
            Some(libc::EPERM) => tr(NOT_YOURS).into(),
            Some(libc::EACCES) => tr("Lowering nice (raising priority) needs root.").into(),
            _ => trf("System error: {e}", &[("e", &e)]),
        }
    }

    // ponytail: macOS has no pidfd, so a PID reused between this check and the call would be hit. That takes a full
    // round of PIDs within microseconds.
    fn alive(k: ProcKey) -> Result<(), String> {
        if started(k.pid) == Some(k.start) { Ok(()) } else { Err(tr(ENDED).into()) }
    }

    pub fn signal(k: ProcKey, s: Sig) -> Result<(), String> {
        alive(k)?;
        let sig = match s {
            Sig::Term => libc::SIGTERM,
            Sig::Kill => libc::SIGKILL,
            Sig::Stop => libc::SIGSTOP,
            Sig::Cont => libc::SIGCONT,
        };
        // SAFETY: kill takes integers only, and `check` keeps the PID above 1, so it never means a group.
        if unsafe { libc::kill(k.pid, sig) } == 0 { Ok(()) } else { Err(error()) }
    }

    pub fn renice(k: ProcKey, nice: i8) -> Result<(), String> {
        alive(k)?;
        // SAFETY: integers only.
        let r = unsafe { libc::setpriority(libc::PRIO_PROCESS, k.pid as libc::id_t, nice.into()) };
        if r == 0 { Ok(()) } else { Err(error()) }
    }

    pub fn pin(_: ProcKey, _: &str, _: Option<u32>) -> Result<(), String> {
        Err(tr(UNSUPPORTED).into())
    }

    /// A stopped process keeps SIGTERM pending, so it has to continue first.
    pub fn end(app: &App) -> Result<(), String> {
        each(app, |k| {
            signal(k, Sig::Term)?;
            // It may be gone already, and that is what was asked for.
            let _ = signal(k, Sig::Cont);
            Ok(())
        })
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use crate::act::NOT_YOURS;
    use crate::i18n::trf;
    use crate::model::Pid;
    use std::collections::HashSet;
    use std::hash::{DefaultHasher, Hash, Hasher};
    use std::io;
    use std::sync::{Mutex, PoisonError};
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, FILETIME, HANDLE, HWND, LPARAM,
    };
    use windows_sys::Win32::System::Threading::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    use windows_sys::core::BOOL;

    // Not in the Win32 headers, but stable since Windows XP and what every process tool uses to suspend.
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtSuspendProcess(process: HANDLE) -> i32;
        fn NtResumeProcess(process: HANDLE) -> i32;
    }

    pub struct Handle(pub HANDLE);
    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: opened in `open`, closed only here.
            unsafe { CloseHandle(self.0) };
        }
    }

    pub fn open(pid: Pid, access: PROCESS_ACCESS_RIGHTS) -> Option<Handle> {
        // SAFETY: integers only. A null handle is turned into None.
        let h = unsafe { OpenProcess(access, 0, pid as u32) };
        (!h.is_null()).then_some(Handle(h))
    }

    fn error() -> String {
        let e = io::Error::last_os_error();
        match e.raw_os_error().map(|c| c as u32) {
            // OpenProcess answers "invalid parameter" for a PID that is not running.
            Some(ERROR_INVALID_PARAMETER) => tr(ENDED).into(),
            Some(ERROR_ACCESS_DENIED) => tr(NOT_YOURS).into(),
            _ => trf("System error: {e}", &[("e", &e)]),
        }
    }

    /// The handle holds on to the process, so checking its start time afterwards rules out a reused PID.
    fn target(k: ProcKey, access: PROCESS_ACCESS_RIGHTS) -> Result<Handle, String> {
        let h = open(k.pid, access | PROCESS_QUERY_LIMITED_INFORMATION).ok_or_else(error)?;
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut made, mut a, mut b, mut c) = (zero, zero, zero, zero);
        let mut code = 0;
        // SAFETY: an open handle and pointers to locals.
        let ok = unsafe {
            GetProcessTimes(h.0, &mut made, &mut a, &mut b, &mut c) != 0 && GetExitCodeProcess(h.0, &mut code) != 0
        };
        if !ok {
            return Err(error());
        }
        // FILETIME counts 100 ns from 1601, sysinfo gives Unix seconds.
        let ticks = (u64::from(made.dwHighDateTime) << 32) | u64::from(made.dwLowDateTime);
        let start = (ticks / 10_000_000).saturating_sub(11_644_473_600);
        const STILL_ACTIVE: u32 = 259;
        if start != k.start || code != STILL_ACTIVE { Err(tr(ENDED).into()) } else { Ok(h) }
    }

    /// Suspended by mach. Windows does not say which processes are suspended.
    // ponytail: a process suspended by another tool, or by an earlier run of mach, shows as running. Reading the wait
    // reason of every thread with NtQuerySystemInformation would tell.
    static FROZEN: Mutex<Option<HashSet<ProcKey>>> = Mutex::new(None);

    pub fn is_frozen(k: ProcKey) -> bool {
        FROZEN.lock().unwrap_or_else(PoisonError::into_inner).as_ref().is_some_and(|s| s.contains(&k))
    }

    pub fn signal(k: ProcKey, s: Sig) -> Result<(), String> {
        match s {
            Sig::Term => {
                target(k, 0)?;
                // Asking a frozen program to close would wait until it is resumed.
                if is_frozen(k) {
                    signal(k, Sig::Cont)?;
                }
                let asked = close_windows(&HashSet::from([k.pid as u32]));
                if asked { Ok(()) } else { Err(tr("This process has no window to close. Use KILL to end it.").into()) }
            }
            Sig::Kill => {
                let h = target(k, PROCESS_TERMINATE)?;
                // SAFETY: an open handle with the right to terminate.
                if unsafe { TerminateProcess(h.0, 1) } != 0 { Ok(()) } else { Err(error()) }
            }
            Sig::Stop | Sig::Cont => {
                let h = target(k, PROCESS_SUSPEND_RESUME)?;
                let mut frozen = FROZEN.lock().unwrap_or_else(PoisonError::into_inner);
                let set = frozen.get_or_insert_default();
                // Suspending counts: twice suspended needs two resumes. One resume too many does nothing.
                if s == Sig::Stop && set.contains(&k) {
                    return Ok(());
                }
                // SAFETY: an open handle with the right to suspend and resume.
                let status = unsafe { if s == Sig::Stop { NtSuspendProcess(h.0) } else { NtResumeProcess(h.0) } };
                if status < 0 {
                    return Err(trf("System error: {e}", &[("e", &format_args!("NTSTATUS {status:#x}"))]));
                }
                if s == Sig::Stop {
                    set.insert(k)
                } else {
                    set.remove(&k)
                };
                Ok(())
            }
        }
    }

    /// When mach closes: nothing would show later that these are suspended, or offer to resume them.
    pub fn thaw_all() {
        let all = FROZEN.lock().unwrap_or_else(PoisonError::into_inner).clone();
        for k in all.into_iter().flatten() {
            let _ = signal(k, Sig::Cont);
        }
    }

    /// Windows has six priority classes instead of 40 nice levels. They are shown as −3 to 2.
    const CLASSES: [(i8, PROCESS_CREATION_FLAGS); 6] = [
        (-3, REALTIME_PRIORITY_CLASS),
        (-2, HIGH_PRIORITY_CLASS),
        (-1, ABOVE_NORMAL_PRIORITY_CLASS),
        (0, NORMAL_PRIORITY_CLASS),
        (1, BELOW_NORMAL_PRIORITY_CLASS),
        (2, IDLE_PRIORITY_CLASS),
    ];

    pub fn priority(h: &Handle) -> Option<i8> {
        // SAFETY: an open handle.
        let class = unsafe { GetPriorityClass(h.0) };
        CLASSES.iter().find(|c| c.1 == class).map(|c| c.0)
    }

    pub fn renice(k: ProcKey, nice: i8) -> Result<(), String> {
        // Realtime starves the mouse and the disk, so it is shown but not offered.
        let class = CLASSES[1..].iter().find(|c| c.0 == nice);
        let class = class.ok_or_else(|| tr("Priority on Windows goes from −2 (high) to 2 (idle).").to_owned())?;
        let h = target(k, PROCESS_SET_INFORMATION)?;
        // SAFETY: an open handle with the right to set the class.
        if unsafe { SetPriorityClass(h.0, class.1) } != 0 { Ok(()) } else { Err(error()) }
    }

    /// Keeps a process on `cores` logical CPUs, or gives back the whole machine. Children inherit it.
    // ponytail: affinity masks reach the 64 CPUs of one processor group. Larger machines need the group functions.
    pub fn pin(k: ProcKey, app: &str, cores: Option<u32>) -> Result<(), String> {
        let h = target(k, PROCESS_SET_INFORMATION)?;
        let (mut own, mut all) = (0usize, 0usize);
        // SAFETY: an open handle and pointers to locals.
        if unsafe { GetProcessAffinityMask(h.0, &mut own, &mut all) } == 0 {
            return Err(error());
        }
        let want = cores.map_or(all, |n| pick(app, n, all));
        // SAFETY: an open handle with the right to set the mask.
        if unsafe { SetProcessAffinityMask(h.0, want) } != 0 { Ok(()) } else { Err(error()) }
    }

    /// `n` CPUs out of `all`, starting at a place that depends on the app so two limited apps rarely share.
    fn pick(app: &str, n: u32, all: usize) -> usize {
        let online: Vec<u32> = (0..usize::BITS).filter(|b| all >> b & 1 == 1).collect();
        let mut h = DefaultHasher::new();
        app.hash(&mut h);
        // Steps of two: neighbouring numbers are usually the two threads of one core.
        let from = (h.finish() as usize % online.len().max(1)) & !1;
        let order = (0..online.len()).step_by(2).chain((1..online.len()).step_by(2));
        order.take(n as usize).map(|i| 1usize << online[(from + i) % online.len()]).sum()
    }

    /// Asks the windows to close, as a click on × does, so programs can still offer to save. An app without a window
    /// is terminated.
    pub fn end(app: &App) -> Result<(), String> {
        let pids: HashSet<u32> = members(&app.key).into_iter().map(|k| k.pid as u32).collect();
        // A frozen program could not answer.
        for k in members(&app.key).into_iter().filter(|k| is_frozen(*k)) {
            let _ = signal(k, Sig::Cont);
        }
        if close_windows(&pids) { Ok(()) } else { each(app, |k| signal(k, Sig::Kill)) }
    }

    /// Posts WM_CLOSE to every visible top-level window of these processes. `false` when there is none.
    fn close_windows(pids: &HashSet<u32>) -> bool {
        struct Search<'a>(&'a HashSet<u32>, bool);
        unsafe extern "system" fn visit(w: HWND, p: LPARAM) -> BOOL {
            // SAFETY: `p` is the `Search` below, which outlives EnumWindows and is not used elsewhere meanwhile.
            unsafe {
                let search = &mut *(p as *mut Search);
                let mut pid = 0;
                GetWindowThreadProcessId(w, &mut pid);
                if search.0.contains(&pid) && IsWindowVisible(w) != 0 {
                    search.1 |= PostMessageW(w, WM_CLOSE, 0, 0) != 0;
                }
            }
            1
        }
        let mut search = Search(pids, false);
        // SAFETY: the callback is valid for the call and gets a pointer to a local that outlives it.
        unsafe { EnumWindows(Some(visit), &raw mut search as LPARAM) };
        search.1
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn picks_separate_cores_inside_the_mask() {
            for app in ["exe:a", "exe:b", "exe:code"] {
                for n in [1, 2, 4] {
                    let got = pick(app, n, 0xff00);
                    assert_eq!((got.count_ones(), got & !0xff00), (n, 0), "{app} {n}");
                }
                assert_eq!(pick(app, 2, 0b1111) & (pick(app, 2, 0b1111) << 1), 0, "two threads of one core");
            }
            assert_eq!(pick("exe:a", 8, 0b11), 0b11);
        }
    }
}

/// These touch only processes the tests start themselves.
#[cfg(all(test, any(windows, target_os = "macos")))]
mod tests {
    use super::*;
    use crate::model::Pid;
    use crate::portable::{is_stopped, started};
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    struct Kid(Child);
    impl Drop for Kid {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    impl Kid {
        fn new() -> Self {
            let (bin, args) =
                if cfg!(windows) { ("ping", ["-n", "300", "127.0.0.1"]) } else { ("tail", ["-n", "1", "-f"]) };
            let mut c = Command::new(bin);
            let c = if cfg!(windows) { c.args(args) } else { c.args(&args[..2]).args([args[2], "/dev/null"]) };
            Kid(c.stdout(std::process::Stdio::null()).spawn().expect("start a child"))
        }
        fn key(&self) -> ProcKey {
            let pid = self.0.id() as Pid;
            ProcKey { pid, start: started(pid).expect("the child is running") }
        }
        fn ended(&mut self) -> bool {
            let from = Instant::now();
            while from.elapsed() < Duration::from_secs(5) {
                if self.0.try_wait().is_ok_and(|s| s.is_some()) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            false
        }
    }

    #[test]
    fn stop_continue_and_kill() {
        let mut kid = Kid::new();
        let k = kid.key();
        for _ in 0..2 {
            run(&Action::Signal(k, Sig::Stop)).expect("stop");
            run(&Action::Signal(k, Sig::Stop)).expect("stopping twice is one stop");
            assert!(is_stopped(k));
            run(&Action::Signal(k, Sig::Cont)).expect("continue");
            assert!(!is_stopped(k));
        }
        run(&Action::Signal(k, Sig::Kill)).expect("kill");
        assert!(kid.ended());
        assert_eq!(run(&Action::Signal(k, Sig::Kill)), Err(ENDED.into()));
    }

    #[test]
    fn another_start_time_is_another_process() {
        let mut kid = Kid::new();
        let k = kid.key();
        assert_eq!(run(&Action::Signal(ProcKey { start: k.start - 1, ..k }, Sig::Kill)), Err(ENDED.into()));
        assert!(kid.0.try_wait().is_ok_and(|s| s.is_none()));
    }

    #[test]
    fn root_and_mach_itself_are_refused() {
        for pid in [0, 1, std::process::id() as Pid] {
            assert!(run(&Action::Signal(ProcKey { pid, start: 0 }, Sig::Kill)).is_err(), "{pid}");
        }
    }

    #[test]
    fn renice_lowers_priority() {
        let kid = Kid::new();
        run(&Action::Renice(kid.key(), 1)).expect("one step down is always allowed");
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;
            let h = open(kid.key().pid, PROCESS_QUERY_LIMITED_INFORMATION).expect("open the child");
            assert_eq!(priority(&h), Some(1));
        }
    }
}
