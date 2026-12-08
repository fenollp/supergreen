use anyhow::{Result, anyhow};
use camino::Utf8PathBuf;

mod blocks;
mod dist;
mod pin;

pub(crate) use blocks::{dist_block, install_block, rustup_init};
#[cfg(test)]
pub(crate) use dist::pinned_archives::dist;
pub(crate) use dist::{DIST_SERVER, Dist, Tarball};
pub(crate) use pin::{Pinned, pinned};

const VERSION: &str = "1.29.0";

static CHECKSUMS: phf::Map<&'static str, &'static str> = phf::phf_map! {
    "aarch64-apple-darwin"      => "aeb4105778ca1bd3c6b0e75768f581c656633cd51368fa61289b6a71696ac7e1",
    "aarch64-unknown-linux-gnu" => "9732d6c5e2a098d3521fca8145d826ae0aaa067ef2385ead08e6feac88fa5792",
    "x86_64-unknown-linux-gnu"  => "4acc9acc76d5079515b46346a485974457b5a79893cfb01112423c89aeb5aa10",
};

/// Path of `$RUSTUP_HOME` eg. `~/.rustup`
pub(crate) fn home() -> Result<Utf8PathBuf> {
    home::rustup_home()
        .map_err(|e| anyhow!("Bad $RUSTUP_HOME or something: {e}"))?
        .try_into()
        .map_err(|e| anyhow!("Corrupted $RUSTUP_HOME path: {e}"))
}
