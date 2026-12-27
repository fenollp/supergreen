use std::{env, fs, process, time::SystemTime};

use anyhow::{Result, anyhow};
use camino::{Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};

use crate::stage::Stage;

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub(crate) struct BuildContext {
    pub(crate) name: Stage,
    /// Actually any BuildKit ctx works, we just only use local paths so far.
    pub(crate) uri: Utf8PathBuf,
}

/// A fresh dir, for a build context: gone once dropped.
pub(crate) struct ContextDir(pub(crate) Utf8PathBuf);

impl ContextDir {
    /// Makes `$TMPDIR/cargo-green-<name>-<nonce>`
    pub(crate) fn new(name: &str) -> Result<Self> {
        Self::within(
            Utf8Path::from_path(&env::temp_dir()).ok_or_else(|| anyhow!("$TMPDIR is not utf-8"))?,
            name,
        )
    }

    /// Makes `<dir>/cargo-green-<name>-<pid>-<nonce>`
    pub(crate) fn within(dir: &Utf8Path, name: &str) -> Result<Self> {
        let dir = dir.join(format!("cargo-green-{name}-{}-{}", process::id(), Self::nonce()?));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    /// Unique per call: for fresh names, and for contents no build has cached yet
    pub(crate) fn nonce() -> Result<u128> {
        Ok(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_nanos())
    }
}

impl Drop for ContextDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
