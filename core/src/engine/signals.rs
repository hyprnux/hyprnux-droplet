//! Signals noted while the package manager runs (D11, Q9).
//!
//! While pacman runs, `SIGINT`, `SIGTERM`, `SIGHUP` and `SIGQUIT` sent to
//! the engine are noted, never ignored: a handler records them, so the
//! engine is not stopped halfway and waits for pacman, with no time limit.
//! A handler is reset by `exec`, so pacman starts with the default action
//! for each and handles them itself; an ignored signal would be inherited.
//! Once pacman has returned, a noted signal stops the run: it is rolled
//! back like a failed step. The previous actions come back when the last
//! [`Noting`] is dropped.

use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::error::DropletError;

/// The signals noted while pacman runs.
pub const NOTED: [libc::c_int; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];

/// The last signal noted.
static LAST: AtomicI32 = AtomicI32::new(0);
/// How many signals were noted since the process started.
static COUNT: AtomicUsize = AtomicUsize::new(0);
/// The live [`Noting`] values, and the actions they replaced.
static HELD: Mutex<Held> = Mutex::new(Held {
    guards: 0,
    old: Vec::new(),
});

struct Held {
    guards: usize,
    old: Vec<(libc::c_int, libc::sigaction)>,
}

// SAFETY: a `sigaction` is plain data (a handler address, a mask, flags);
// it is only read back by `sigaction(2)`, under the lock.
unsafe impl Send for Held {}

extern "C" fn note(signal: libc::c_int) {
    // Atomic stores only: safe in a signal handler.
    LAST.store(signal, Ordering::SeqCst);
    COUNT.fetch_add(1, Ordering::SeqCst);
}

/// Signals are noted while this lives; [`Noting::noted`] says whether one
/// came since it was made.
#[derive(Debug)]
pub struct Noting {
    seen: usize,
}

impl Noting {
    /// Installs the handler, unless another [`Noting`] already did.
    pub fn start() -> Result<Self, DropletError> {
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        if held.guards == 0 {
            held.old = install()?;
        }
        held.guards += 1;
        Ok(Self {
            seen: COUNT.load(Ordering::SeqCst),
        })
    }

    /// The last signal noted since this was made, if any.
    pub fn noted(&self) -> Option<libc::c_int> {
        (COUNT.load(Ordering::SeqCst) != self.seen).then(|| LAST.load(Ordering::SeqCst))
    }
}

impl Drop for Noting {
    fn drop(&mut self) {
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        held.guards -= 1;
        if held.guards == 0 {
            restore(&std::mem::take(&mut held.old));
        }
    }
}

/// Sets the noting handler on each of [`NOTED`] and returns the actions it
/// replaced; on an error, the ones already set are put back.
fn install() -> Result<Vec<(libc::c_int, libc::sigaction)>, DropletError> {
    // SAFETY: a zeroed `sigaction` is valid; its fields are set below.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = note as extern "C" fn(libc::c_int) as libc::sighandler_t;
    action.sa_flags = libc::SA_RESTART;
    // SAFETY: the mask is owned by `action`, a valid `sigset_t`.
    unsafe { libc::sigemptyset(&mut action.sa_mask) };
    let mut old = Vec::new();
    for signal in NOTED {
        // SAFETY: zeroed is a valid `sigaction` to receive the old action.
        let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: both pointers are to live `sigaction` values, and the
        // handler only does atomic stores.
        let rc = unsafe { libc::sigaction(signal, &action, &mut previous) };
        if rc != 0 {
            let source = std::io::Error::last_os_error();
            restore(&old);
            return Err(DropletError::PacmanFailed {
                action: "start",
                status: format!("signal {signal} cannot be noted: {source}"),
                outcome: "pacman is not started".to_string(),
            });
        }
        old.push((signal, previous));
    }
    Ok(old)
}

fn restore(old: &[(libc::c_int, libc::sigaction)]) {
    for (signal, previous) in old {
        // SAFETY: `previous` was filled by `sigaction(2)` for this signal.
        unsafe { libc::sigaction(*signal, previous, std::ptr::null_mut()) };
    }
}

/// Tests that note signals or start a fake pacman run one at a time: the
/// handler and the count are global to the test process.
#[cfg(test)]
pub(crate) fn serial() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(signal: libc::c_int) -> libc::sighandler_t {
        // SAFETY: zeroed is a valid `sigaction` to receive the action.
        let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: a null new action only reads the current one.
        let rc = unsafe { libc::sigaction(signal, std::ptr::null(), &mut current) };
        assert_eq!(rc, 0);
        current.sa_sigaction
    }

    // Q9: while noting, each signal has the noting handler, never
    // SIG_IGN; nested values keep it; the last one puts the old back.
    #[test]
    fn test_q9_signals_noted_never_ignored_then_restored() {
        let _serial = serial();
        let before: Vec<_> = NOTED.iter().map(|s| action(*s)).collect();
        let handler = note as extern "C" fn(libc::c_int) as libc::sighandler_t;
        let outer = Noting::start().unwrap();
        let inner = Noting::start().unwrap();
        for signal in NOTED {
            assert_eq!(action(signal), handler, "signal {signal}");
            assert_ne!(action(signal), libc::SIG_IGN, "signal {signal}");
        }
        drop(inner);
        assert_eq!(action(libc::SIGINT), handler);
        assert_eq!(outer.noted(), None);
        drop(outer);
        let after: Vec<_> = NOTED.iter().map(|s| action(*s)).collect();
        assert_eq!(after, before);
    }
}
