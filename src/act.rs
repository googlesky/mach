//! What mach can do to a process or an app. Each system carries it out in a file of its own.

use crate::i18n::key;
use crate::model::{App, Guard, ProcKey};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(not(target_os = "linux"))]
mod portable;
#[cfg(target_os = "linux")]
pub use linux::run;
#[cfg(not(target_os = "linux"))]
pub use portable::*;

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

/// Why limiting, freezing and ending are not allowed. Returns the key, the display site calls `tr`.
pub fn reason(g: Guard) -> Option<&'static str> {
    match g {
        Guard::Free => None,
        Guard::Own => Some(key("mach is running here")),
        Guard::Session => Some(key("Part of your desktop session, touching it may kill your screen")),
        Guard::NoPerm if cfg!(windows) => Some(key("Needs administrator rights")),
        Guard::NoPerm => Some(key("Needs root")),
    }
}
