//! Where a runner's executable is

use std::sync::OnceLock;

use anyhow::{Result, anyhow};
use camino::Utf8PathBuf;

use super::Runner;

#[cfg(test)]
thread_local! {
    /// What runs in place of the runner, for the test on this thread
    pub(crate) static FAKE_EXECUTABLE: std::cell::Cell<Option<&'static Utf8PathBuf>> =
        const { std::cell::Cell::new(None) };
}

impl Runner {
    /// Resolve to an executable binary.
    pub(crate) fn executable(&self) -> Result<&'static Utf8PathBuf> {
        #[cfg(test)]
        if let Some(exe) = FAKE_EXECUTABLE.get() {
            return Ok(exe);
        }

        static EXE: OnceLock<Utf8PathBuf> = OnceLock::new();
        if let Some(exe) = EXE.get() {
            return Ok(exe);
        }

        // Its siblings (eg. nix-store) are found next to it
        let runner = match self {
            Self::Nix => "nix-build".to_owned(),
            Self::Buildkit | Self::Podman => "buildctl".to_owned(),
            _ => self.to_string(),
        };
        let exe = which::which(&runner).map_err(|e| anyhow!("No such {self} runner: {e}"))?;
        let exe = exe.try_into().map_err(|e| anyhow!("Path to {runner} is not utf-8: {e}"))?;

        let _ = EXE.set(exe);
        Ok(EXE.get().unwrap())
    }
}
