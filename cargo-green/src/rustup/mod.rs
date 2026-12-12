use anyhow::{Result, anyhow};
use camino::Utf8PathBuf;

mod blocks;
mod dist;
mod pin;

pub(crate) use blocks::{dist_block, install_block};
#[cfg(test)]
pub(crate) use dist::pinned_archives::{dist, faked};
pub(crate) use dist::{DIST_SERVER, Dist, Tarball};
pub(crate) use pin::{Pinned, pinned};

/// Path of `$RUSTUP_HOME` eg. `~/.rustup`
pub(crate) fn home() -> Result<Utf8PathBuf> {
    home::rustup_home()
        .map_err(|e| anyhow!("Bad $RUSTUP_HOME or something: {e}"))?
        .try_into()
        .map_err(|e| anyhow!("Corrupted $RUSTUP_HOME path: {e}"))
}
