//! Signals, for a library inside a program that is not ours.
//!
//! A write to a connection that the server has closed raises `SIGPIPE`, and a program that did not
//! ask otherwise is ended by it. A Rust program asks otherwise when it starts, and a C program that
//! loads this library has not.

use std::marker::PhantomData;
use std::mem::MaybeUninit;

/// Those that say that a thread itself went wrong. They are of no use to another one.
const OF_A_THREAD: [libc::c_int; 7] = [
    libc::SIGSEGV,
    libc::SIGBUS,
    libc::SIGFPE,
    libc::SIGILL,
    libc::SIGABRT,
    libc::SIGTRAP,
    libc::SIGSYS,
];

/// While it lives, its thread hears nothing of a set of signals. If `SIGPIPE` is in the set, one
/// that came meanwhile was of this library, and the program never hears of it.
pub(crate) struct Quiet {
    before: libc::sigset_t,
    had_pipe: bool,
    /// The mask is the thread's.
    _here: PhantomData<*const ()>,
}

fn pipe() -> libc::sigset_t {
    let mut set = MaybeUninit::uninit();
    // SAFETY: `sigemptyset` fills the set, and `SIGPIPE` is a signal.
    unsafe {
        libc::sigemptyset(set.as_mut_ptr());
        libc::sigaddset(set.as_mut_ptr(), libc::SIGPIPE);
        set.assume_init()
    }
}

/// All that come from outside.
fn from_outside() -> libc::sigset_t {
    let mut set = MaybeUninit::uninit();
    // SAFETY: `sigfillset` fills the set, and each of the others is a signal.
    unsafe {
        libc::sigfillset(set.as_mut_ptr());
        for signal in OF_A_THREAD {
            libc::sigdelset(set.as_mut_ptr(), signal);
        }
        set.assume_init()
    }
}

fn is_pipe_pending() -> bool {
    let mut set = MaybeUninit::uninit();
    // SAFETY: `sigpending` fills the set if it returns 0, and only then is it read.
    unsafe {
        libc::sigpending(set.as_mut_ptr()) == 0
            && libc::sigismember(set.as_ptr(), libc::SIGPIPE) == 1
    }
}

impl Quiet {
    /// For a call into the library: no `SIGPIPE`. Ctrl-C and the like come as always.
    pub(crate) fn of_broken_pipes() -> Self {
        Self::of(&pipe())
    }

    /// While threads are started, which inherit this: the program's signals are for its own threads.
    pub(crate) fn of_all() -> Self {
        Self::of(&from_outside())
    }

    fn of(set: &libc::sigset_t) -> Self {
        let had_pipe = is_pipe_pending();
        let mut before = MaybeUninit::zeroed();
        // SAFETY: both point to sets that live. A set of zeros is a valid one (empty), if this
        // should fail, which it does only for a wrong first argument.
        let before = unsafe {
            libc::pthread_sigmask(libc::SIG_BLOCK, set, before.as_mut_ptr());
            before.assume_init()
        };
        Self {
            before,
            had_pipe,
            _here: PhantomData,
        }
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        if !self.had_pipe && is_pipe_pending() {
            let (pipe, now) = (
                pipe(),
                libc::timespec {
                    tv_sec: 0,
                    tv_nsec: 0,
                },
            );
            // SAFETY: both live, and nobody wants to know more about the signal.
            unsafe { libc::sigtimedwait(&raw const pipe, std::ptr::null_mut(), &raw const now) };
        }
        // SAFETY: `before` is what the thread had.
        unsafe {
            libc::pthread_sigmask(
                libc::SIG_SETMASK,
                &raw const self.before,
                std::ptr::null_mut(),
            );
        }
    }
}

/// For a thread of the library itself, as long as it runs.
pub(crate) fn for_good() {
    std::mem::forget(Quiet::of_all());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raise() {
        // SAFETY: to this thread, which has it blocked.
        unsafe { libc::pthread_kill(libc::pthread_self(), libc::SIGPIPE) };
    }

    fn is_blocked(signal: libc::c_int) -> bool {
        let mut now = MaybeUninit::uninit();
        // SAFETY: a null set changes nothing, and `now` is filled.
        unsafe {
            libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), now.as_mut_ptr());
            libc::sigismember(now.as_ptr(), signal) == 1
        }
    }

    #[test]
    fn what_was_raised_meanwhile_is_gone_and_the_rest_is_as_before() {
        {
            let _quiet = Quiet::of_broken_pipes();
            assert!(is_blocked(libc::SIGPIPE) && !is_blocked(libc::SIGINT));
            raise();
            assert!(is_pipe_pending());
        }
        assert!(!is_pipe_pending() && !is_blocked(libc::SIGPIPE));
        // One that the program has waiting itself stays.
        let _own = Quiet::of(&pipe());
        raise();
        drop(Quiet::of_broken_pipes());
        assert!(is_pipe_pending() && is_blocked(libc::SIGPIPE));
    }

    #[test]
    fn a_thread_of_the_library_has_no_signal_from_outside() {
        let thread = std::thread::spawn(|| {
            for_good();
            let outside = [libc::SIGINT, libc::SIGTERM, libc::SIGPIPE, libc::SIGUSR1];
            outside.iter().all(|s| is_blocked(*s)) && !is_blocked(libc::SIGSEGV)
        });
        assert!(thread.join().unwrap());
    }
}
