use std::{env, fs, time::SystemTime};

use anyhow::Result;
use camino::Utf8PathBuf;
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
        let dir = env::temp_dir().join(format!("cargo-green-{name}-{}", Self::nonce()?));
        let dir = Utf8PathBuf::try_from(dir)?;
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
