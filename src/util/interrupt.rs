use std::sync::atomic::{AtomicU8, Ordering};

static PRESSES: AtomicU8 = AtomicU8::new(0);

/// Install the SIGINT / Ctrl-C handler.
pub fn install() -> anyhow::Result<()> {
    match ctrlc::set_handler(|| {
        if PRESSES.fetch_add(1, Ordering::SeqCst) >= 1 {
            // Second Ctrl-C: kill the runs in flight and give up immediately
            crate::timer::tree::kill_all();
            // no destructor runs on exit: drop a half-written evidence staging directory
            crate::evidence::cleanup_staging();
            std::process::exit(130);
        }
        // The measured commands run in process groups (Job Objects on
        // Windows) of their own, which the terminal does not signal: stop the
        // whole tree of every run in flight.
        crate::timer::tree::interrupt();
    }) {
        Ok(()) => Ok(()),
        Err(ctrlc::Error::MultipleHandlers) => Ok(()),
        Err(e) => Err(anyhow::anyhow!("Failed to set Ctrl-C handler: {e}")),
    }
}

/// Returns true if a Ctrl-C signal has been received.
pub fn interrupted() -> bool {
    PRESSES.load(Ordering::SeqCst) > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_install_is_idempotent() {
        let res1 = install();
        assert!(res1.is_ok());
        let res2 = install();
        assert!(res2.is_ok());
    }
}
