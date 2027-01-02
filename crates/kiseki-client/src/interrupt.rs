//! Ctrl-C while a call waits: for the Python library. Python hears a signal only when its own code
//! runs, and a call can wait for as long as a tenant asks for more than it may.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

/// How often the program is asked. A person should not notice it.
const ASK_EVERY: Duration = Duration::from_millis(100);

type Ask = Rc<dyn Fn() -> bool>;

thread_local! {
    static ASK: RefCell<Option<Ask>> = const { RefCell::new(None) };
}

/// Puts back what was there, also if the call panics.
struct Before(Option<Ask>);

impl Drop for Before {
    fn drop(&mut self) {
        ASK.set(self.0.take());
    }
}

/// Does `call`. While it waits, `ask` is asked on this thread whether the program wants it to end.
/// Once it does, all that waits in this call ends with `EINTR`, and that is returned, too.
///
/// `ask` is called with files locked, so it must not use the library, nor have the program run.
#[cfg_attr(not(any(feature = "python", test)), allow(dead_code))]
pub(crate) fn unless<T>(ask: impl Fn() -> bool + 'static, call: impl FnOnce() -> T) -> (T, bool) {
    let is_over = Rc::new(Cell::new(false));
    let heard = Rc::clone(&is_over);
    // It says so once, and what comes after in the same call must not wait either.
    let ask = move || {
        heard.set(heard.get() || ask());
        heard.get()
    };
    let before = Before(ASK.replace(Some(Rc::new(ask))));
    let done = call();
    drop(before);
    (done, is_over.get())
}

/// `f`, or `EINTR`. It has to be polled on the thread of the call, as `block_on` does.
pub(crate) async fn or_interrupted<F: Future>(f: F) -> Result<F::Output, i32> {
    // Nobody is asked in a mount, nor for C, where a signal does what the program said.
    if ASK.with_borrow(Option::is_none) {
        return Ok(f.await);
    }
    tokio::pin!(f);
    loop {
        if let Ok(done) = tokio::time::timeout(ASK_EVERY, &mut f).await {
            return Ok(done);
        }
        let ask = ASK.with_borrow(Clone::clone);
        if ask.is_some_and(|ask| ask()) {
            return Err(libc::EINTR);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_that_waits_ends_when_it_is_told_and_others_do_not() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let forever = || rt.block_on(or_interrupted(std::future::pending::<()>()));
        let asked = Rc::new(Cell::new(0));
        let count = Rc::clone(&asked);
        let ask = move || {
            count.set(count.get() + 1);
            count.get() == 2
        };
        let (both, is_over) = unless(ask, || (forever(), forever()));
        assert_eq!(both, (Err(libc::EINTR), Err(libc::EINTR)));
        assert_eq!((is_over, asked.get()), (true, 2));
        let (done, is_over) = unless(|| true, || rt.block_on(or_interrupted(async { 7 })));
        assert_eq!((done, is_over), (Ok(7), false), "it did not wait");
        assert!(ASK.with_borrow(Option::is_none));
    }
}
