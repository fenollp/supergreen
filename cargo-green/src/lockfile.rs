//! The workspace's `Cargo.lock` as it stands (we never write nor update it)

use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
};

use anyhow::{Error, Result, anyhow};
use camino::Utf8Path;
use cargo_lock::{Lockfile, SourceId, Version as SemVer};
use log::debug;

// TODO: when cargo installing or building without a lockfile
// we can wrap the version picking process to favor cache-hot versions
// Then this'll help: https://github.com/pubgrub-rs/pubgrub

/// A `cargo update` may (un)bump unrelated crates, in a flaky way.
///
/// Open issues:
/// * [cargo update -p SPEC can silently downgrade dependencies of other packages when multi-major ranges are used](https://github.com/rust-lang/cargo/issues/5529)
/// * [unrelated dependency changed in Cargo.lock when updating another dependency](https://github.com/rust-lang/cargo/issues/14115)
/// * [Cargo downgrades transitive dependency that should not change](https://github.com/rust-lang/cargo/issues/14446)
/// * [Unstable lockfile between cargo update runs](https://github.com/rust-lang/cargo/issues/15513)
const FLAKY: &[&str] = &[
    // Keep these sorted
    "windows-sys",
];

/// A Cargo.lock file crate entry
type Locked<'a> = (&'a str, &'a SemVer);

/// A crate off crates.io
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Crate {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) checksum: String,
}

/// A Cargo.lock newtype
pub(crate) struct CargoLock(Lockfile);

impl FromStr for CargoLock {
    type Err = Error;

    fn from_str(toml: &str) -> Result<Self> {
        Ok(Self(toml.parse()?))
    }
}

impl CargoLock {
    /// Reads the `Cargo.lock` of the workspace rooted there.
    pub(crate) fn read(wroot: &Utf8Path) -> Result<Self> {
        let path = wroot.join("Cargo.lock");
        debug!("using lockfile at {path}");
        Lockfile::load(&path).map(Self).map_err(|e| anyhow!("Bad lockfile {path}: {e}"))
    }

    /// The crates of crates.io. Local packages have no checksum, so aren't listed.
    #[must_use]
    pub(crate) fn crates(&self) -> Vec<Crate> {
        self.0
            .packages
            .iter()
            .filter(|pkg| pkg.source.as_ref().is_none_or(SourceId::is_default_registry))
            .filter_map(|pkg| {
                Some(Crate {
                    name: pkg.name.to_string(),
                    version: pkg.version.to_string(),
                    checksum: pkg.checksum.as_ref()?.to_string(),
                })
            })
            .collect()
    }

    /// URL and commit of each git dependency the builder can fetch on its own: it has no SSH keys.
    #[must_use]
    pub(crate) fn gits(&self) -> Vec<(String, String)> {
        let gits: BTreeSet<_> = self
            .0
            .packages
            .iter()
            .filter_map(|pkg| pkg.source.as_ref())
            .filter(|source| source.is_git())
            .filter(|source| matches!(source.url().scheme(), "https" | "http" | "git"))
            .filter_map(|source| Some((source.url().to_string(), source.precise()?.to_owned())))
            .collect();
        gits.into_iter().collect()
    }

    /// Every package, of every platform and feature.
    #[must_use]
    pub(crate) fn packages(&self) -> BTreeSet<(String, SemVer)> {
        self.0.packages.iter().map(|pkg| (pkg.name.to_string(), pkg.version.clone())).collect()
    }

    /// Whether some package, depends on other versions of [`FLAKY`] crates.
    #[must_use]
    pub(crate) fn has_flaky_changes_since(&self, before: Option<&Self>) -> bool {
        let Some(before) = before else { return false };
        let now = self.flaky_dependencies();
        before
            .flaky_dependencies()
            .into_iter()
            .any(|(package, then)| now.get(&package).is_some_and(|now| *now != then))
    }

    /// The [`FLAKY`] crates each package depends on.
    fn flaky_dependencies(&self) -> BTreeMap<Locked<'_>, BTreeSet<Locked<'_>>> {
        self.0
            .packages
            .iter()
            .map(|pkg| {
                let flaky = pkg
                    .dependencies
                    .iter()
                    .map(|dep| (dep.name.as_str(), &dep.version))
                    .filter(|(name, _)| FLAKY.contains(name))
                    .collect();
                ((pkg.name.as_str(), &pkg.version), flaky)
            })
            .collect()
    }
}

#[cfg(test)]
mod what_got_locked {
    use anyhow::Result;
    use test_case::test_case;

    use super::CargoLock;
    use crate::{PKG, workspace};

    #[test]
    fn this_workspace() -> Result<()> {
        let lock = CargoLock::read(&workspace::root()?)?;

        // Local packages are listed too, yet have no checksum to be fetched with
        assert!(lock.packages().iter().any(|(name, _)| name == PKG));
        let crates = lock.crates();
        assert!(!crates.is_empty() && !crates.iter().any(|c| c.name == PKG), "{crates:?}");
        Ok(())
    }

    /// `rustix` and `tempfile` depending on these, among versions of a flaky crate and of another.
    fn lock(rustix: &[&str], tempfile: &[&str]) -> CargoLock {
        let package = |name: &str, version: &str, dependencies: &[&str]| {
            format!(
                "[[package]]\nname = {name:?}\nversion = {version:?}\ndependencies = {dependencies:?}\n"
            )
        };
        [
            "version = 4\n".to_owned(),
            package("rustix", "1.0.0", rustix),
            package("tempfile", "3.0.0", tempfile),
            package("libc", "0.2.1", &[]),
            package("libc", "0.2.2", &[]),
            package("windows-sys", "0.52.0", &[]),
            package("windows-sys", "0.61.2", &[]),
        ]
        .concat()
        .parse()
        .unwrap()
    }

    const OLD: &str = "windows-sys 0.52.0";
    const NEW: &str = "windows-sys 0.61.2";

    #[test_case(&[NEW], &[OLD], false; "nothing")]
    #[test_case(&[OLD], &[OLD], true; "a downgrade")]
    #[test_case(&[NEW], &[NEW], true; "an upgrade")]
    #[test_case(&[NEW], &[], true; "a removal")]
    fn flaky_changes(rustix: &[&str], tempfile: &[&str], flaky: bool) {
        let before = lock(&[NEW], &[OLD]);
        assert_eq!(lock(rustix, tempfile).has_flaky_changes_since(Some(&before)), flaky);
    }

    #[test]
    fn changes_to_other_crates() {
        let before = lock(&["libc 0.2.1"], &[]);
        assert!(!lock(&["libc 0.2.2"], &[]).has_flaky_changes_since(Some(&before)));
    }
}

#[cfg(test)]
mod git_going {
    use super::CargoLock;

    #[test]
    fn each_fetchable_repo_and_commit_once() {
        let package = |name: &str, source: &str| {
            format!(
                "[[package]]\nname = \"{name}\"\nversion = \"1.0.0\"\nsource = \"{source}\"\n\n"
            )
        };
        let lockfile = [
            package(
                "a",
                "git+https://github.com/o/repo?branch=dev#1111111111111111111111111111111111111111",
            ),
            package(
                "b",
                "git+https://github.com/o/repo?branch=dev#1111111111111111111111111111111111111111",
            ),
            package(
                "c",
                "git+https://github.com/o/repo.git?tag=v1#2222222222222222222222222222222222222222",
            ),
            package(
                "d",
                "git+ssh://git@github.com/o/private#3333333333333333333333333333333333333333",
            ),
            package("e", "registry+https://github.com/rust-lang/crates.io-index"),
        ]
        .concat();
        assert_eq!(
            lockfile.parse::<CargoLock>().unwrap().gits(),
            [
                ("https://github.com/o/repo".to_owned(), "1".repeat(40)),
                ("https://github.com/o/repo.git".to_owned(), "2".repeat(40)),
            ]
        );
    }
}
