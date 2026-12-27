use std::sync::{Mutex, MutexGuard, PoisonError};

/// What cargo reads from us, as `$RUSTC_WRAPPER`: build scripts' `cargo::` instructions on
/// stdout, rustc's diagnostics on stderr.
pub(crate) trait Cargo: Send + Sync {
    /// Where lines wait while held
    fn held(&self) -> &Held;

    /// Says `line` on `stream`, now
    fn say(&self, stream: Stream, line: &str);

    fn stdout(&self, line: &str) {
        self.tell(Stream::Stdout, line);
    }

    fn stderr(&self, line: &str) {
        self.tell(Stream::Stderr, line);
    }

    fn tell(&self, stream: Stream, line: &str) {
        if let Some(lines) = self.held().lock().as_mut() {
            lines.push((stream, line.to_owned()));
            return;
        }
        self.say(stream, line);
    }

    /// From now on, lines wait for [`Cargo::release`]: so an attempt may fail unheard.
    fn hold(&self) {
        let _ = self.held().lock().get_or_insert_default();
    }

    /// Stops holding lines: returns those held, in order, for [`Cargo::say`] to say or not.
    fn release(&self) -> Vec<(Stream, String)> {
        self.held().lock().take().unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Stream {
    Stdout,
    Stderr,
}

/// Lines told while held: `None` when not.
#[derive(Debug, Default)]
pub(crate) struct Held(Mutex<Option<Vec<(Stream, String)>>>);

impl Held {
    fn lock(&self) -> MutexGuard<'_, Option<Vec<(Stream, String)>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
