//! What cargo was called on, going by its arguments.

use anyhow::{Result, anyhow};
use camino::{Utf8Path, Utf8PathBuf};
use cargo_metadata::MetadataCommand;
use pico_args::Arguments;

/// The root dir of the workspace: whichever dir under it we're called from, that's where its
/// `Cargo.lock` is and where `rustc` gets run on local code from.
/// As with cargo, only `--manifest-path` changes it: never `--package`.
pub(crate) fn root() -> Result<Utf8PathBuf> {
    root_of(argument("--manifest-path")?.as_deref())
}

/// The manifest to read our settings from, for the workspace rooted there.
///
/// FIXME: when cargo install-ing, root crate's code isn't local (yet)
/// Meaning accessing its TOML metadata nor its locked deps is possible.
/// cc <https://github.com/rust-lang/cargo/issues/9700>
pub(crate) fn manifest(wroot: &Utf8Path, pwd: &Utf8Path) -> Result<Utf8PathBuf> {
    if let Some(manifest) = argument("--manifest-path")? {
        return Ok(manifest);
    }
    // This is probably not correct: `--package` names a package, not its dir
    if let Some(package) = argument(["-p", "--package"])? {
        let manifest = manifest_in(&pwd.join(package));
        if manifest.exists() {
            return Ok(manifest);
        }
    }
    Ok(manifest_in(wroot))
}

/// The dir `cargo install` runs `rustc` on local code from: with `--path`, that workspace's root.
#[must_use]
pub(crate) fn install_root(pwd: &Utf8Path) -> Utf8PathBuf {
    // Whatever's wrong with `--path` is for cargo to say
    argument("--path")
        .ok()
        .flatten()
        .and_then(|path| root_of(Some(&manifest_in(&path))).ok())
        .unwrap_or_else(|| pwd.to_owned())
}

fn manifest_in(dir: &Utf8Path) -> Utf8PathBuf {
    dir.join("Cargo.toml")
}

/// The value cargo was given for this option, if any.
fn argument(option: impl Into<pico_args::Keys>) -> Result<Option<Utf8PathBuf>> {
    let value: Option<String> = Arguments::from_env()
        .opt_value_from_str(option)
        .map_err(|e| anyhow!("Failed parsing cargo args: {e}"))?;
    Ok(value.map(Into::into))
}

/// Asks cargo, about that manifest or the one it'd find on its own.
fn root_of(manifest: Option<&Utf8Path>) -> Result<Utf8PathBuf> {
    let mut metadata = MetadataCommand::new();
    metadata.no_deps();
    if let Some(manifest) = manifest {
        metadata.manifest_path(manifest);
    }
    let metadata = metadata.exec().map_err(|e| anyhow!("Failed running cargo metadata: {e}"))?;
    Ok(metadata.workspace_root)
}

#[cfg(test)]
mod where_cargo_was_pointed {
    use std::env;

    use anyhow::Result;
    use camino::Utf8PathBuf;

    use super::{manifest, manifest_in, root, root_of};

    #[test]
    fn the_workspace_s_root_not_a_member_s_dir() -> Result<()> {
        // Tests run from the member's dir, where there's no lockfile.
        // Read at run time: as compiled by `cargo green`, it's a path in containers.
        let member = Utf8PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
        let wroot = root()?;
        assert_ne!(wroot, member);
        assert!(wroot.join("Cargo.lock").exists(), "{wroot}");
        assert_eq!(manifest(&wroot, &member)?, manifest_in(&wroot));
        assert_eq!(root_of(Some(&manifest_in(&member)))?, wroot);
        Ok(())
    }
}
