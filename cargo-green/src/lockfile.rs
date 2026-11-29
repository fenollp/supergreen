use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, anyhow};
use camino::{Utf8Path, Utf8PathBuf};
use cargo_lock::{Lockfile, Package, SourceId, Version};
use cargo_metadata::MetadataCommand;
use log::debug;
use pico_args::Arguments;

// TODO: when cargo installing or building without a lockfile
// we can wrap the version picking process to favor cache-hot versions
// Then this'll help: https://github.com/pubgrub-rs/pubgrub

/// The workspace's `Cargo.lock`, as it stands: we never write nor update it.
pub(crate) fn load(workspace: &Utf8Path) -> Result<Lockfile> {
    let path = workspace.join("Cargo.lock");
    debug!("using lockfile at {path}");
    Lockfile::load(&path).map_err(|e| anyhow!("Failed to read {path}: {e}"))
}

/// The crates.io packages, with their checksums.
#[must_use]
pub(crate) fn locked_crates(lockfile: &Lockfile) -> Vec<(String, String, String)> {
    lockfile
        .packages
        .iter()
        .filter(|pkg| pkg.source.as_ref().is_none_or(SourceId::is_default_registry))
        .filter_map(|Package { name, version, checksum, .. }| {
            Some((name.to_string(), version.to_string(), checksum.as_ref()?.to_string()))
        })
        .collect()
}

/// Every package, of every platform and feature.
#[must_use]
pub(crate) fn locked_packages(lockfile: &Lockfile) -> BTreeSet<(String, Version)> {
    lockfile.packages.iter().map(|pkg| (pkg.name.to_string(), pkg.version.clone())).collect()
}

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

/// Whether some package, in both lockfiles, now depends on other versions of [`FLAKY`] crates.
#[must_use]
pub(crate) fn changes_flaky_transitives(before: &Lockfile, after: &Lockfile) -> bool {
    type Deps<'a> = BTreeSet<(&'a str, &'a Version)>;

    fn by_dependent(lockfile: &Lockfile) -> BTreeMap<(&str, &Version), Deps<'_>> {
        lockfile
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

    let after = by_dependent(after);
    by_dependent(before)
        .into_iter()
        .any(|(dependent, was)| after.get(&dependent).is_some_and(|now| *now != was))
}

fn package_arg(args: &mut Arguments) -> Result<Option<String>> {
    args.opt_value_from_str(["-p", "--package"])
        .map_err(|e| anyhow!("Failed parsing cargo args: {e}"))
}

fn manifest_path_arg(args: &mut Arguments) -> Result<Option<String>> {
    args.opt_value_from_str("--manifest-path")
        .map_err(|e| anyhow!("Failed parsing cargo args: {e}"))
}

/// The root dir of the workspace cargo was called on: whichever dir under it we're called from, that's
/// where its `Cargo.lock` is and where `rustc` gets run on local code from.
/// As with cargo, only `--manifest-path` changes it: never `--package`.
pub(crate) fn workspace_root() -> Result<Utf8PathBuf> {
    workspace_root_of(manifest_path_arg(&mut Arguments::from_env())?)
}

/// This build's manifest, and its [`workspace_root`].
///
/// FIXME: when cargo install-ing, root crate's code isn't local (yet)
/// Meaning accessing its TOML metadata nor its locked deps is possible.
/// cc <https://github.com/rust-lang/cargo/issues/9700>
pub(crate) fn find_manifest(pwd: &Utf8Path) -> Result<(Utf8PathBuf, Utf8PathBuf)> {
    let root = workspace_root()?;

    let mut args = Arguments::from_env();
    if let Some(manifest_path) = manifest_path_arg(&mut args)? {
        return Ok((manifest_path.into(), root));
    }
    // This is probably not correct
    if let Some(package) = package_arg(&mut args)? {
        let manifest_path = pwd.join(package).join("Cargo.toml");
        if manifest_path.exists() {
            return Ok((manifest_path, root));
        }
    }
    let manifest_path = root.join("Cargo.toml");
    Ok((manifest_path, root))
}

/// The dir `cargo install` runs `rustc` on local code from: with `--path`, that workspace's root.
#[must_use]
pub(crate) fn install_root(pwd: &Utf8Path) -> Utf8PathBuf {
    let path: Option<String> = Arguments::from_env().opt_value_from_str("--path").ok().flatten();
    path.and_then(|path| {
        let manifest_path = Utf8Path::new(&path).join("Cargo.toml");
        // Whatever's wrong with it is for cargo to say
        workspace_root_of(Some(manifest_path.into_string())).ok()
    })
    .unwrap_or_else(|| pwd.to_owned())
}

fn workspace_root_of(manifest_path: Option<String>) -> Result<Utf8PathBuf> {
    let mut metadata = MetadataCommand::new();
    metadata.no_deps();
    if let Some(manifest_path) = manifest_path {
        metadata.manifest_path(manifest_path);
    }
    let metadata = metadata.exec().map_err(|e| anyhow!("Failed running cargo metadata: {e}"))?;
    Ok(metadata.workspace_root)
}

#[cfg(test)]
mod where_the_lock_is_kept {
    use std::env;

    use anyhow::Result;
    use camino::Utf8PathBuf;
    use cargo_lock::Lockfile;

    use super::{
        changes_flaky_transitives, find_manifest, load, locked_crates, locked_packages,
        workspace_root_of,
    };

    #[test]
    fn locks_of_this_workspace() -> Result<()> {
        let lockfile = load(&workspace_root_of(None)?)?;

        // Path packages are listed too, yet have no checksum to be fetched with
        let ours = |name: &str| name == crate::PKG;
        assert!(locked_packages(&lockfile).iter().any(|(name, _)| ours(name)));
        let crates = locked_crates(&lockfile);
        assert!(!crates.is_empty() && !crates.iter().any(|(name, ..)| ours(name)), "{crates:?}");
        Ok(())
    }

    #[test]
    fn flaky_deps_changes() {
        let lockfile = |rustix: &[&str], tempfile: &[&str]| {
            let pkg = |name, version, deps| {
                format!(
                    "[[package]]\nname = {name:?}\nversion = {version:?}\ndependencies = {deps:?}\n"
                )
            };
            let toml = format!(
                r#"version = 4
{rustix}
{tempfile}
{libc1}
{libc2}
{flaky1}
{flaky2}
"#,
                rustix = pkg("rustix", "1.0.0", rustix),
                tempfile = pkg("tempfile", "3.0.0", tempfile),
                libc1 = pkg("libc", "0.2.1", &[]),
                libc2 = pkg("libc", "0.2.2", &[]),
                flaky1 = pkg("windows-sys", "0.52.0", &[]),
                flaky2 = pkg("windows-sys", "0.61.2", &[]),
            );
            toml.parse::<Lockfile>().unwrap()
        };
        let (old, new) = (&["windows-sys 0.52.0"], &["windows-sys 0.61.2"]);
        let before = lockfile(new, old);

        assert!(!changes_flaky_transitives(&before, &before));
        assert!(changes_flaky_transitives(&before, &lockfile(old, old)), "a downgrade");
        assert!(changes_flaky_transitives(&before, &lockfile(new, new)), "an upgrade");
        assert!(changes_flaky_transitives(&before, &lockfile(new, &[])), "a removal");

        let before = lockfile(&["libc 0.2.1"], &[]);
        assert!(!changes_flaky_transitives(&before, &lockfile(&["libc 0.2.2"], &[])), "not flaky");
    }

    #[test]
    fn the_workspace_s_root_not_a_member_s_dir() -> Result<()> {
        // Tests run from the member's dir, where there's no lockfile.
        // Read at run time: as compiled by `cargo green`, it's a path in containers.
        let member_dir = Utf8PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
        let (manifest_path, root) = find_manifest(&member_dir)?;
        assert_eq!(manifest_path, root.join("Cargo.toml"));
        assert_ne!(root, member_dir);
        assert!(root.join("Cargo.lock").exists(), "{root}");

        let member = member_dir.join("Cargo.toml");
        assert_eq!(workspace_root_of(Some(member.into_string()))?, root);
        Ok(())
    }
}
