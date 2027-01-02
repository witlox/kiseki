//! Who can look at the keys in this process's memory (I-O7, ADR-018).
//!
//! [`shut_out`] refuses every other program of the same user: no debugger, and no reading of
//! `/proc/<pid>/mem`. Root can still do both. [`signs`] says what can be seen of that, and of a
//! guard that somebody took away.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// How often to look.
const EVERY: Duration = Duration::from_secs(1);

/// The process stood still if it did not look for so long. A debugger stops all its threads, this
/// watch among them, and is gone again when they go on.
const STOOD_STILL: Duration = Duration::from_secs(5);

/// A sign that comes and goes is told again after this long, not each time.
const AGAIN_AFTER: Duration = Duration::from_secs(600);

/// What shows that somebody may get at the memory of this process.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Sign {
    /// A debugger or tracer is attached to one of its threads.
    Debugger,
    /// A core file can be written again.
    CoreDumps,
    /// Other programs of its user may read its memory again.
    Readable,
    /// It was started with a library from outside.
    Preloaded,
    /// It did not run for a while.
    StoodStill,
    /// Whether a debugger is attached cannot be found out.
    Blind,
}

impl Sign {
    /// All of them.
    pub const ALL: [Self; 6] = [
        Self::Debugger,
        Self::CoreDumps,
        Self::Readable,
        Self::Preloaded,
        Self::StoodStill,
        Self::Blind,
    ];

    /// For a metric.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Debugger => "debugger",
            Self::CoreDumps => "core_dumps",
            Self::Readable => "readable",
            Self::Preloaded => "preloaded",
            Self::StoodStill => "stood_still",
            Self::Blind => "blind",
        }
    }

    /// For a person, about "the process".
    #[must_use]
    pub const fn text(self) -> &'static str {
        match self {
            Self::Debugger => "a debugger is attached to the process, and can read the keys in it",
            Self::CoreDumps => {
                "core dumps of the process are allowed again, and would have the keys in them"
            }
            Self::Readable => "other programs of its user may read the memory of the process again",
            Self::Preloaded => {
                "the process was started with a library from outside (LD_PRELOAD, LD_AUDIT or \
                 /etc/ld.so.preload)"
            }
            Self::StoodStill => {
                "the process did not run for five seconds or more: a debugger may have held it \
                 and read the keys in it, if it was not stopped or short of processor time"
            }
            Self::Blind => "the process cannot find out whether a debugger is attached to it",
        }
    }
}

/// Lets no other program of this process's user attach to it or read its memory. Ends with an
/// `execve`.
///
/// # Errors
/// The kernel refuses, or the platform has no such call.
pub fn shut_out() -> std::io::Result<()> {
    crate::mem_protect::set_readable(false)
}

/// What is to be seen now.
#[must_use]
pub fn signs() -> BTreeSet<Sign> {
    let traced = is_traced();
    [
        (matches!(traced, Ok(true)), Sign::Debugger),
        (traced.is_err(), Sign::Blind),
        (crate::mem_protect::dumps_core(), Sign::CoreDumps),
        (crate::mem_protect::is_readable(), Sign::Readable),
        (is_preloaded(), Sign::Preloaded),
    ]
    .into_iter()
    .filter_map(|(there, sign)| there.then_some(sign))
    .collect()
}

/// As it was at the start: later neither changes what the process runs.
fn is_preloaded() -> bool {
    static AT_START: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AT_START.get_or_init(|| {
        let set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
        let listed = std::fs::read_to_string("/etc/ld.so.preload");
        set("LD_PRELOAD") || set("LD_AUDIT") || listed.is_ok_and(|l| !l.trim().is_empty())
    })
}

/// A debugger attaches to threads one by one, so each is asked.
fn is_traced() -> std::io::Result<bool> {
    for thread in std::fs::read_dir("/proc/self/task")? {
        match std::fs::read_to_string(thread?.path().join("status")) {
            Ok(status) if names_a_tracer(&status) => return Ok(true),
            Ok(_) => {}
            // It has ended meanwhile.
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(libc::ESRCH) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

/// Looks all the time, on a thread of its own, and gives `each` what there is, until it answers
/// `false`. Whatever `each` has to wait for it does elsewhere: time that it takes is time in which
/// the process looks as if it stood still.
///
/// # Errors
/// There is no thread for it.
pub fn watch(
    each: impl FnMut(Instant, BTreeSet<Sign>) -> bool + Send + 'static,
) -> std::io::Result<()> {
    watch_at(EVERY, STOOD_STILL, each)
}

/// [`watch`], for a test that cannot wait so long.
///
/// # Errors
/// As there.
#[doc(hidden)]
pub fn watch_at(
    every: Duration,
    stood_still: Duration,
    mut each: impl FnMut(Instant, BTreeSet<Sign>) -> bool + Send + 'static,
) -> std::io::Result<()> {
    let looks = move || {
        let mut last = Instant::now();
        loop {
            let now = Instant::now();
            let mut there = signs();
            if now.saturating_duration_since(last) >= stood_still {
                there.insert(Sign::StoodStill);
            }
            last = now;
            if !each(now, there) {
                return;
            }
            std::thread::sleep(every);
        }
    };
    let thread = std::thread::Builder::new().name("kiseki-onlookers".into());
    thread.spawn(looks).map(|_| ())
}

/// Of `/proc/<pid>/status`.
fn names_a_tracer(status: &str) -> bool {
    let tracer = status.lines().find_map(|l| l.strip_prefix("TracerPid:"));
    tracer.is_some_and(|pid| pid.trim() != "0")
}

/// Which signs somebody has been told.
#[derive(Debug, Default)]
pub struct Told(BTreeMap<Sign, Last>);

#[derive(Debug)]
struct Last {
    told: Instant,
    there: bool,
}

impl Told {
    /// Those of `there`, seen `now`, that have to be told: one that was not there at the last look,
    /// unless it was told a short while ago.
    pub fn news(&mut self, now: Instant, there: &BTreeSet<Sign>) -> Vec<Sign> {
        let mut news = Vec::new();
        for sign in Sign::ALL {
            let is = there.contains(&sign);
            match self.0.get_mut(&sign) {
                None if is => {
                    self.0.insert(
                        sign,
                        Last {
                            told: now,
                            there: true,
                        },
                    );
                    news.push(sign);
                }
                None => {}
                Some(last) => {
                    let over = now.saturating_duration_since(last.told) >= AGAIN_AFTER;
                    if is && !last.there && over {
                        last.told = now;
                        news.push(sign);
                    }
                    // One that is back too soon counts as new until it has been told.
                    last.there = is && (last.there || over);
                }
            }
        }
        news
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tracer_is_any_but_zero() {
        let status = |pid: &str| format!("Name:\tkiseki\nPid:\t7\nTracerPid:\t{pid}\nUid:\t1\n");
        assert!(names_a_tracer(&status("4711")));
        assert!(!names_a_tracer(&status("0")));
        assert!(!names_a_tracer("Name:\tkiseki\n"));
    }

    #[test]
    fn a_sign_is_told_when_it_comes_and_not_each_time() {
        let start = Instant::now();
        let after = |secs| start + Duration::from_secs(secs);
        let (none, debugger) = (BTreeSet::new(), BTreeSet::from([Sign::Debugger]));
        let mut told = Told::default();
        let nothing: [Sign; 0] = [];
        assert_eq!(told.news(after(0), &none), nothing);
        assert_eq!(told.news(after(5), &debugger), [Sign::Debugger]);
        assert_eq!(told.news(after(1000), &debugger), nothing, "it never left");
        let both = BTreeSet::from([Sign::Debugger, Sign::CoreDumps]);
        assert_eq!(told.news(after(1005), &both), [Sign::CoreDumps]);
        // It comes and goes.
        assert_eq!(told.news(after(1010), &none), nothing);
        assert_eq!(told.news(after(1015), &debugger), [Sign::Debugger]);
        assert_eq!(told.news(after(1020), &none), nothing);
        assert_eq!(told.news(after(1025), &debugger), nothing, "a moment ago");
        assert_eq!(
            told.news(after(1620), &debugger),
            [Sign::Debugger],
            "still there"
        );
        assert_eq!(told.news(after(1625), &debugger), nothing);
    }
}
