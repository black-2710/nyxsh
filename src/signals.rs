//! Ctrl-C handling for work that runs inside the shell process itself
//! (`findbig`, `watch`, ...). External programs get their own process group
//! and receive Ctrl-C directly; in-process commands poll `interrupted()`.

use std::sync::atomic::{AtomicBool, Ordering};

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigint(_sig: libc::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

/// Interactive shells call this once at startup (instead of ignoring SIGINT).
pub fn install_sigint_flag() {
    unsafe {
        libc::signal(
            libc::SIGINT,
            on_sigint as extern "C" fn(libc::c_int) as libc::sighandler_t,
        );
    }
}

/// True if Ctrl-C was pressed since the last `clear()`.
pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

pub fn clear() {
    INTERRUPTED.store(false, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_can_be_set_and_cleared() {
        clear();
        assert!(!interrupted());
        on_sigint(libc::SIGINT);
        assert!(interrupted());
        clear();
        assert!(!interrupted());
    }
}
