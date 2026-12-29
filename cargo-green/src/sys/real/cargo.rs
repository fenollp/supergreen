use crate::sys::{Cargo, Held, Stream};

#[derive(Default)]
pub(crate) struct RealCargo {
    held: Held,
}

impl Cargo for RealCargo {
    fn held(&self) -> &Held {
        &self.held
    }

    fn say(&self, stream: Stream, line: &str) {
        match stream {
            Stream::Stdout => println!("{line}"),
            Stream::Stderr => eprintln!("{line}"),
        }
    }
}
