use anyhow::{Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use log::{debug, info};
use serde::{Deserialize, Serialize};

use crate::{
    dirs::Paths,
    stage::{AsBlock, AsStage, NamedStage, Stage},
    sys::fs,
};

const HOME: &str = "registry/src";

impl Paths {
    #[must_use]
    pub(crate) fn cratesio_home(&self) -> Utf8PathBuf {
        self.cargo_home.join(HOME)
    }

    /// Where cargo keeps the `.crate` files that a crates.io sources dir was unpacked from
    #[must_use]
    pub(crate) fn cratesio_cache_of(&self, index: &str) -> Utf8PathBuf {
        self.cargo_home.join("registry/cache").join(index)
    }

    /// Names of the crates.io sources dirs found, as cargo made them: `index.crates.io-<hash>`
    pub(crate) fn cratesio_indexes(&self) -> Result<Vec<String>> {
        let home = self.cratesio_home();
        if !fs().exists(&home) {
            return Ok(vec![]);
        }
        let dirs = fs().read_dir(&home).map_err(|e| anyhow!("Failed `ls {home}`: {e}"))?;
        let mut names: Vec<_> = dirs
            .iter()
            .filter(|dir| fs().is_dir(dir))
            .filter_map(|dir| dir.file_name())
            .filter(|name| name.starts_with("index.crates.io-"))
            .map(ToOwned::to_owned)
            .collect();
        names.sort();
        Ok(names)
    }

    #[must_use]
    pub(crate) fn is_cratesio(&self, path: &Utf8Path) -> bool {
        path.starts_with(self.cratesio_home())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub(crate) struct Cratesio {
    stage: Stage,
    extracted: Utf8PathBuf,
    name: String,
    name_dash_version: String,
    hash: String,
}

impl AsBlock for Cratesio {
    fn as_block(&self) -> Option<String> {
        let Self { stage, name, name_dash_version, hash, .. } = self;
        let add = add_step(name, name_dash_version, hash);
        Some(format!(
            r#"
FROM scratch AS {stage}
{add}
"#,
            add = add.trim(),
        ))
    }
}

impl AsStage for Cratesio {
    fn name(&self) -> &Stage {
        &self.stage
    }

    fn mounts(&self) -> impl IntoIterator<Item = (Option<Utf8PathBuf>, Utf8PathBuf, bool)> {
        let Self { extracted, name_dash_version, .. } = self;
        [(Some(format!("/{name_dash_version}").into()), extracted.clone(), false)]
    }
}

/// `CARGO_MANIFEST_DIR="$CARGO_HOME/registry/src/index.crates.io-<hash>/pico-args-0.5.0"`
///
/// The `<hash>` dir is taken as cargo made it, whatever it is: it's found in this very path.
/// It is cargo's `short_hash` of the registry's `SourceId`: 16 hex digits of a SipHash-1-3 over the
/// source's kind and canonical URL. Since cargo 1.85 that hasher is cargo's own, so the hash is
/// the same on every host; before, `std`'s unspecified one made it vary with cargo's version.
/// Either way, builds see the path that the host has.
pub(crate) async fn named_stage(paths: &Paths, pkg_manifest_dir: &Utf8Path) -> Result<NamedStage> {
    let Some(name_dash_version) = pkg_manifest_dir.file_name() else {
        bail!("BUG: malformed pkg_manifest_dir: {pkg_manifest_dir}")
    };
    let Some(name) = name_of(name_dash_version) else {
        bail!("BUG: not a <name>-<version> dir: {pkg_manifest_dir}")
    };
    let Some(index) = pkg_manifest_dir.parent().and_then(Utf8Path::file_name) else {
        bail!("BUG: no registry dir in pkg_manifest_dir: {pkg_manifest_dir}")
    };
    let stage = Stage::cratesio(name_dash_version)?;

    let cached = paths.cratesio_cache_of(index).join(format!("{name_dash_version}.crate"));

    info!("opening (RO) crate tarball {cached}");
    let hash = fs()
        .sha256(&cached) //TODO: read from lockfile, see cargo_green::prebuild()
        .await
        .map_err(|e| anyhow!("Failed reading {cached}: {e}"))?;
    debug!("crate sha256 for {stage}: {hash}");

    Ok(NamedStage::Cratesio(Cratesio {
        stage,
        extracted: paths.rewrite(pkg_manifest_dir).into(),
        name: name.to_owned(),
        name_dash_version: name_dash_version.to_owned(),
        hash,
    }))
}

/// Split a `<name>-<version>` pair, assuming names have no dots
/// so the first one is the version's
#[must_use]
fn name_of(name_dash_version: &str) -> Option<&str> {
    let (name_dash_major, _) = name_dash_version.split_once('.')?;
    let (name, major) = name_dash_major.rsplit_once('-')?;
    (!major.is_empty() && major.bytes().all(|b| b.is_ascii_digit())).then_some(name)
}

#[test]
fn crate_names() {
    assert_eq!(name_of("cxx-1.0.197"), Some("cxx"));
    assert_eq!(name_of("utf-8-0.7.6"), Some("utf-8"));
    assert_eq!(name_of("bzip2-sys-0.1.11+1.0.8"), Some("bzip2-sys"));
    assert_eq!(name_of("foo-1.0.0-rc.1"), Some("foo"));
    assert_eq!(name_of("foo-2-1.0.0"), Some("foo-2"));
    assert_eq!(name_of("foo"), None);
    assert_eq!(name_of("foo-.1"), None);
    assert_eq!(name_of("foo-x.1"), None);
}

// [Consider making the src cache read-only](https://github.com/rust-lang/cargo/issues/9455)
//
// Why `--chown=0:0`: `ADD` otherwise gives files the owners the tarball `.crate` recorded.
// Rootless runners can fail to do so, e.g. on `pin-utils-0.1.0`:
//   failed to Lchown ".gitignore" for UID 460880, GID 5001: invalid argument
// cf [docs: say who owns the files ADD extracts from an archive](https://github.com/moby/buildkit/pull/7474)
// Cargo parity: cargo ignores those owners. Run as root, cargo 1.100.0 unpacks that file as 0:0
// (the archive says 460880/5001) and keeps its mode (640), which `--chown` also does.
#[must_use]
pub(crate) fn add_step(name: &str, name_dash_version: &str, hash: &str) -> String {
    format!(
        r#"
ADD --chown=0:0 --unpack --checksum=sha256:{hash} \
  https://static.crates.io/crates/{name}/{name_dash_version}.crate /
"#
    )
}

#[cfg(test)]
mod as_stage {
    use camino::Utf8PathBuf;

    use super::{Paths, named_stage};
    use crate::sys::{Sys, fake::FakeFs};

    const INDEX: &str = "index.crates.io-1949cf8c6b5b557f";

    fn describe_crate(name: &str, version: &str) -> String {
        describe_crate_in(INDEX, name, version)
    }

    fn describe_crate_in(index: &str, name: &str, version: &str) -> String {
        let wroot: Utf8PathBuf = "/home/u/thecrate".into();
        let cargo_home: Utf8PathBuf = "/home/u/.cargo".into();
        let manifest_dir = cargo_home.join(format!("registry/src/{index}/{name}-{version}"));

        let fs = FakeFs::new();
        fs.file(cargo_home.join(format!("registry/cache/{index}/{name}-{version}.crate")), "");
        let _guard = Sys::install(Sys { fs, ..Sys::fake() });

        let paths = Paths {
            cargo_home,
            host_target_dir: Some(wroot.join("target")),
            wroot,
            ..Default::default()
        };
        let fut = named_stage(&paths, &manifest_dir);
        use tokio::runtime::Builder;
        let ns = Builder::new_current_thread().build().unwrap().block_on(fut).unwrap();
        ns.describe()
    }

    #[test]
    fn the_index_dir_name_is_kept_as_is() {
        assert_snapshots_eq!(
            describe_crate("pico-args", "0.5.0"),
            snapbox::str![[r#"
[Cratesio]
stage = "cratesio-pico-args-0.5.0"
extracted = "$CARGO_HOME/registry/src/index.crates.io-1949cf8c6b5b557f/pico-args-0.5.0"
name = "pico-args"
name_dash_version = "pico-args-0.5.0"
hash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"

# as_block
FROM scratch AS cratesio-pico-args-0.5.0
ADD --chown=0:0 --unpack --checksum=sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855 \
  https://static.crates.io/crates/pico-args/pico-args-0.5.0.crate /

# mounts
/pico-args-0.5.0 -> $CARGO_HOME/registry/src/index.crates.io-1949cf8c6b5b557f/pico-args-0.5.0

"#]]
        );
    }

    #[test]
    fn whatever_the_index_dir_is_called_is_kept() {
        for index in ["index.crates.io-6f17d22bba15001f", "index.crates.io-f9fd03f8c3c43dd1"] {
            let described = describe_crate_in(index, "anyhow", "1.0.100");
            assert!(
                described.contains(&format!("$CARGO_HOME/registry/src/{index}/anyhow-1.0.100")),
                "{described}"
            );
        }
    }

    #[test]
    fn name_has_dashes_and_version_has_many_digits() {
        assert_snapshots_eq!(
            describe_crate("bzip2-sys", "0.1.11+1.0.8"),
            snapbox::str![[r#"
[Cratesio]
stage = "cratesio-bzip2-sys-0.1.11-1.0.8"
extracted = "$CARGO_HOME/registry/src/index.crates.io-1949cf8c6b5b557f/bzip2-sys-0.1.11+1.0.8"
name = "bzip2-sys"
name_dash_version = "bzip2-sys-0.1.11+1.0.8"
hash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"

# as_block
FROM scratch AS cratesio-bzip2-sys-0.1.11-1.0.8
ADD --chown=0:0 --unpack --checksum=sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855 \
  https://static.crates.io/crates/bzip2-sys/bzip2-sys-0.1.11+1.0.8.crate /

# mounts
/bzip2-sys-0.1.11+1.0.8 -> $CARGO_HOME/registry/src/index.crates.io-1949cf8c6b5b557f/bzip2-sys-0.1.11+1.0.8

"#]]
        );
    }
}
