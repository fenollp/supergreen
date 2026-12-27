use std::sync::{Arc, Mutex, MutexGuard};

use crate::sys::{
    Cargo, Held, Stream,
    Stream::{Stderr, Stdout},
};

/// Keeps what cargo would have read, in order.
pub(crate) struct FakeCargo {
    lines: Mutex<Vec<(Stream, String)>>,
    held: Held,
}

impl FakeCargo {
    #[must_use]
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self { lines: Mutex::default(), held: Held::default() })
    }

    fn lock(&self) -> MutexGuard<'_, Vec<(Stream, String)>> {
        self.lines.lock().unwrap()
    }

    #[must_use]
    pub(crate) fn read(&self, stream: Stream) -> Vec<String> {
        self.lock().iter().filter(|(s, _)| *s == stream).map(|(_, l)| l.clone()).collect()
    }
}

impl Cargo for FakeCargo {
    fn held(&self) -> &Held {
        &self.held
    }

    fn say(&self, stream: Stream, line: &str) {
        self.lock().push((stream, line.to_owned()));
    }
}

#[test]
fn held_lines_wait_to_be_said_or_not() {
    let cargo = FakeCargo::new();
    cargo.stdout("a");
    cargo.hold();
    cargo.stderr("b");
    cargo.stdout("c");
    assert_eq!(cargo.read(Stdout), ["a"]);
    assert_eq!(cargo.read(Stderr), [""; 0]);
    let held = cargo.release();
    assert_eq!(held, [(Stderr, "b".to_owned()), (Stdout, "c".to_owned())]);
    cargo.stderr("d");
    assert_eq!(cargo.read(Stderr), ["d"]);
    assert_eq!(cargo.release(), []);
}
