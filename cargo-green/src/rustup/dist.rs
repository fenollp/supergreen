use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, anyhow, bail};
use camino::Utf8Path;
use serde::{Deserialize, Serialize};
use url::Url;

use super::Pinned;
use crate::{all_our_envs::RUSTUP_DIST_SERVER, green::Green, sys::fs};

/// Rustup's default dist server: where it downloads channel manifests and components from.
pub(crate) const DIST_SERVER: &str = "https://static.rust-lang.org";

impl Green {
    /// The user's `$RUSTUP_DIST_SERVER`, unless it is [`DIST_SERVER`]
    pub(crate) fn dist_server_mirror(&self) -> Result<Option<Url>> {
        let Some(server) = self.env.get_nonempty(RUSTUP_DIST_SERVER!()) else { return Ok(None) };
        if server.trim_end_matches('/') == DIST_SERVER {
            return Ok(None);
        }
        let url =
            Url::parse(server).map_err(|e| anyhow!("Bad {RUSTUP_DIST_SERVER}={server:?}: {e}"))?;
        Ok(Some(url))
    }
}

#[test]
fn dist_server_mirror_is_only_another_server() {
    use crate::redact::Vars;

    let mirror = |server: &str| {
        let green =
            Green { env: Vars::from([(RUSTUP_DIST_SERVER!(), server)]), ..Default::default() };
        green.dist_server_mirror().map(|url| url.map(String::from))
    };
    assert_eq!(mirror("").unwrap(), None);
    assert_eq!(mirror(DIST_SERVER).unwrap(), None);
    assert_eq!(mirror(&format!("{DIST_SERVER}/")).unwrap(), None);
    assert_eq!(mirror("https://rsproxy.cn").unwrap().as_deref(), Some("https://rsproxy.cn/"));
    assert_eq!(
        mirror("https://example.org/rustup/").unwrap().as_deref(),
        Some("https://example.org/rustup/")
    );
    assert!(mirror("rsproxy.cn").is_err());
}

/// What installing a toolchain takes, each archive pinned by checksum: so that BuildKit
/// installs it, without `rustup-init` nor network.
///
/// Archives get `ADD --unpack`ed then `COPY`ed into the toolchain, as rustup would (rustup 1.29's
/// `DistributableToolchain::install` then `Manifestation::update`, for
/// `rustup-init … --profile minimal --default-toolchain T`):
/// 1. For each package of the profile, plus components and targets asked for: it downloads its
///    `[pkg.<name>.target.<triple>]`'s `xz_url` (preferred over `url`), checks it against
///    `xz_hash`, then copies the files its `<component>/manifest.in` lists into the toolchain,
///    keeping that list as `lib/rustlib/manifest-<name>` (see [`Tarball`]).
/// 2. It writes `lib/rustlib/components` (in no set order: see [`super::blocks`]),
///    `multirust-config.toml` and `rust-installer-version`.
///
/// What's left out is only of use to a `rustup` binary, which then isn't there: the channel
/// manifest it keeps (as `lib/rustlib/multirust-channel-manifest.toml`), its own proxies
/// (`$CARGO_HOME/bin/cargo`, …: links to the toolchain's binaries take their place) and
/// settings (`$RUSTUP_HOME/settings.toml`, `$RUSTUP_HOME/update-hashes/T`).
///
/// NOTE: should a crate's build turn out to call `rustup` or `cargo +T` (e.g. a `build.rs`
/// running `rustup component add …`), here's what bringing them back takes, easiest first:
/// * The binary and its proxies: `rustup-init` *is* `rustup` (it acts on its `argv[0]`), and the
///   `same_files_as_rustup_init` test `ADD --checksum`s it, by host. `COPY` it as
///   `$CARGO_HOME/bin/rustup`, then `ln -s rustup` each proxy (in place of our links to the
///   toolchain's binaries): `cargo`, `cargo-clippy`, `cargo-fmt`, `cargo-miri`, `clippy-driver`,
///   `rls`, `rust-analyzer`, `rust-gdb`, `rust-gdbgui`, `rust-lldb`, `rustc`, `rustdoc`,
///   `rustfmt`. What they run then gets rustup's env too: `LD_LIBRARY_PATH` (the toolchain's
///   `lib/`), `RUST_RECURSION_COUNT` and `RUSTUP_TOOLCHAIN_SOURCE`. Costs ~20MB per base image.
/// * `$RUSTUP_HOME/settings.toml`: fixed text, `version = "12"`, `default_host_triple`,
///   `default_toolchain = T`, `profile = "minimal"` and an empty `[overrides]`. Also
///   `$CARGO_HOME/env`, and empty `$RUSTUP_HOME/downloads/` and `$RUSTUP_HOME/tmp/`.
/// * `$RUSTUP_HOME/update-hashes/T`: the SHA256 of the channel manifest, i.e. of
///   `dist/<date>/channel-rust-<channel>.toml`, from its `.sha256` sibling (one more download,
///   when pinning). Without it, `rustup update` merely re-downloads that manifest.
/// * The hard one, `lib/rustlib/multirust-channel-manifest.toml`: rustup re-serializes the channel
///   manifest it parsed, so the published file isn't byte-identical to it. `ADD --checksum` the
///   published one in its place: rustup reads it just as well (`rustup component add` needs it).
///   Matching bytes would mean following rustup's serializer, release after release.
///
/// Then drop them from what `blocks`'s `same_files_as_rustup_init` test lets differ.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct Dist {
    /// The packages of the minimal profile
    pub(crate) minimal: Vec<String>,
    /// What components are also named, e.g. `clippy` for `clippy-preview`
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) renames: BTreeMap<String, String>,
    /// Package => target (or `*`) => tarball path under `dist/` and its SHA256
    pub(crate) pkgs: BTreeMap<String, BTreeMap<String, (String, String)>>,
}

/// A component's archive, e.g. `dist/2026-03-05/cargo-1.94.0-x86_64-unknown-linux-gnu.tar.xz`
///
/// It unpacks into a directory named after it, holding the installer's files (`components`,
/// `install.sh`, …) and the component's own: e.g. `cargo/` or `rust-std-x86_64-unknown-linux-gnu/`,
/// which holds what goes into the toolchain, plus its `manifest.in` listing that.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Tarball {
    /// The package, as the manifest names it: e.g. `clippy-preview`
    pub(crate) pkg: String,
    /// Its target, unless it has none: e.g. `rust-src`
    pub(crate) target: Option<String>,
    /// Under `dist/`
    pub(crate) path: String,
    pub(crate) sha256: String,
}

impl Tarball {
    /// Rustup's name for the component: `<pkg>-<target>`, or `<pkg>` when it has no target
    #[must_use]
    pub(crate) fn name(&self) -> String {
        match self.target {
            Some(ref target) => format!("{}-{target}", self.pkg),
            None => self.pkg.clone(),
        }
    }

    /// What the archive unpacks into: its name without extensions
    #[must_use]
    pub(crate) fn dir(&self) -> &str {
        let name = self.path.rsplit('/').next().unwrap_or_default();
        name.strip_suffix(".tar.xz").unwrap_or(name)
    }
}

impl Dist {
    /// The archives of `components` (and of `target`'s std) and of the minimal profile, for
    /// `host`: sorted by package then target, as rustup lists them.
    pub(crate) fn tarballs(
        &self,
        host: &str,
        components: &[String],
        target: Option<&str>,
    ) -> Result<Vec<Tarball>> {
        let mut wanted: Vec<(&str, &str)> =
            self.minimal.iter().map(|p| (p.as_str(), host)).collect();
        for component in components {
            let pkg = self.renames.get(component).unwrap_or(component);
            wanted.push((pkg, host));
        }
        if let Some(target) = target {
            wanted.push(("rust-std", target));
        }

        let mut tarballs = BTreeSet::new();
        for (pkg, target) in wanted {
            let Some(targets) = self.pkgs.get(pkg) else { bail!("No package {pkg:?}") };
            let (target, (path, sha256)) = match targets.get(target) {
                Some(tarball) => (Some(target.to_owned()), tarball.clone()),
                None => match targets.get("*") {
                    Some(tarball) => (None, tarball.clone()),
                    // Rustup skips unavailable packages of profiles (e.g. rust-mingw off Windows)
                    None if self.minimal.iter().any(|p| p == pkg) && target == host => continue,
                    None => bail!("No package {pkg:?} for {target}"),
                },
            };
            let _ = tarballs.insert(Tarball { pkg: pkg.to_owned(), target, path, sha256 });
        }
        Ok(tarballs.into_iter().collect())
    }
}

impl Pinned {
    /// Finds the URLs to download and their checksums, off the manifest the host's rustup
    /// installed this toolchain with (having checked it against the dist server's checksum).
    pub(crate) fn dist(&self, components: &[String], rustup_home: &Utf8Path) -> Result<Dist> {
        let path = rustup_home
            .join("toolchains")
            .join(&self.name)
            .join("lib/rustlib/multirust-channel-manifest.toml");
        let manifest =
            fs().read_to_string(&path).map_err(|e| anyhow!("Failed reading {path}: {e}"))?;
        dist_of(&manifest, components).map_err(|e| anyhow!("Failed parsing manifest {path}: {e}"))
    }

    /// Those of [`BUILDS_WITH`] the host's toolchain has: builds should have them too.
    #[must_use]
    pub(crate) fn installed_that_build(&self, rustup_home: &Utf8Path) -> Vec<String> {
        let path = rustup_home.join("toolchains").join(&self.name).join("lib/rustlib/components");
        let Ok(txt) = fs().read_to_string(&path) else { return vec![] };
        installed_that_build(&txt, &self.host)
    }
}

/// Components that change what `rustc` builds, when installed:
/// * `rust-src`: then `rustc` writes where std's sources are (rather than `/rustc/<commit>/`) into
///   what it builds
/// * `rustc-dev`: `rustc_private` crates need it
const BUILDS_WITH: &[&str] = &["rust-src", "rustc-dev"];

/// Reads rustup's `lib/rustlib/components`: one `<pkg>[-<target>]` per line
fn installed_that_build(components: &str, host: &str) -> Vec<String> {
    let suffix = format!("-{host}");
    components
        .lines()
        .map(|line| line.strip_suffix(&suffix).unwrap_or(line))
        .filter(|pkg| BUILDS_WITH.contains(pkg))
        .map(ToOwned::to_owned)
        .collect()
}

#[test]
fn only_components_that_change_builds_get_mirrored() {
    let host = "x86_64-unknown-linux-gnu";
    let components = format!(
        "cargo-{host}\nclippy-preview-{host}\nrust-std-{host}\nrustc-{host}\nrust-docs-{host}\n\
         rust-std-wasm32-unknown-unknown\nrust-src\nrustc-dev-{host}\nrustc-dev-wasm32-unknown-unknown\n"
    );
    assert_eq!(installed_that_build(&components, host), ["rust-src", "rustc-dev"]);
    assert!(installed_that_build(&format!("rustc-{host}\n"), host).is_empty());
}

/// Reads the minimal profile, renames and packages off a channel manifest. Keeps only the
/// packages that matter: the profile's, `components`, and every target's std.
fn dist_of(manifest: &str, components: &[String]) -> Result<Dist> {
    #[derive(Deserialize)]
    struct Manifest {
        profiles: BTreeMap<String, Vec<String>>,
        #[serde(default)]
        renames: BTreeMap<String, Rename>,
        pkg: BTreeMap<String, Pkg>,
    }
    #[derive(Deserialize)]
    struct Rename {
        to: String,
    }
    #[derive(Deserialize)]
    struct Pkg {
        target: BTreeMap<String, Target>,
    }
    #[derive(Deserialize)]
    struct Target {
        available: bool,
        xz_url: Option<String>,
        xz_hash: Option<String>,
    }

    let Manifest { mut profiles, renames, pkg } = toml::from_str(manifest)?;
    let minimal = profiles.remove("minimal").ok_or_else(|| anyhow!("no minimal profile"))?;
    let renames: BTreeMap<_, _> =
        renames.into_iter().map(|(from, Rename { to })| (from, to)).collect();

    let keep = |name: &str| {
        name == "rust-std"
            || minimal.iter().any(|p| p == name)
            || components.iter().any(|c| c == name || renames.get(c).is_some_and(|to| to == name))
    };
    let prefix = format!("{DIST_SERVER}/dist/");
    let mut pkgs = BTreeMap::new();
    for (name, Pkg { target }) in pkg {
        if !keep(&name) {
            continue;
        }
        let mut targets = BTreeMap::new();
        for (triple, Target { available, xz_url, xz_hash }) in target {
            let (true, Some(url), Some(hash)) = (available, xz_url, xz_hash) else { continue };
            let Some(path) = url.strip_prefix(&prefix) else {
                bail!("{name} for {triple} isn't on {DIST_SERVER}: {url}")
            };
            let _ = targets.insert(triple, (path.to_owned(), hash));
        }
        let _ = pkgs.insert(name, targets);
    }
    Ok(Dist { minimal, renames, pkgs })
}

#[cfg(test)]
pub(crate) mod pinned_archives {
    use std::collections::BTreeMap;

    use super::{Dist, Tarball, dist_of};

    /// A trimmed channel manifest, as rustup keeps it
    pub(crate) const MANIFEST: &str = r#"
manifest-version = "2"
date = "2026-03-05"

[pkg.cargo.target.x86_64-unknown-linux-gnu]
available = true
xz_url = "https://static.rust-lang.org/dist/2026-03-05/cargo-1.94.0-x86_64-unknown-linux-gnu.tar.xz"
xz_hash = "8e17624f3de39e079845bfb25ed15a042f4b50ceca78e37c56c4b9b15949b9f7"

[pkg.clippy-preview.target.x86_64-unknown-linux-gnu]
available = true
xz_url = "https://static.rust-lang.org/dist/2026-03-05/clippy-1.94.0-x86_64-unknown-linux-gnu.tar.xz"
xz_hash = "1111111111111111111111111111111111111111111111111111111111111111"

[pkg.rust-docs.target.x86_64-unknown-linux-gnu]
available = true
xz_url = "https://static.rust-lang.org/dist/2026-03-05/rust-docs-1.94.0-x86_64-unknown-linux-gnu.tar.xz"
xz_hash = "2222222222222222222222222222222222222222222222222222222222222222"

[pkg.rust-mingw.target.x86_64-pc-windows-gnu]
available = true
xz_url = "https://static.rust-lang.org/dist/2026-03-05/rust-mingw-1.94.0-x86_64-pc-windows-gnu.tar.xz"
xz_hash = "3333333333333333333333333333333333333333333333333333333333333333"

[pkg.rust-src.target."*"]
available = true
xz_url = "https://static.rust-lang.org/dist/2026-03-05/rust-src-1.94.0.tar.xz"
xz_hash = "4444444444444444444444444444444444444444444444444444444444444444"

[pkg.rust-std.target.wasm32-unknown-unknown]
available = true
xz_url = "https://static.rust-lang.org/dist/2026-03-05/rust-std-1.94.0-wasm32-unknown-unknown.tar.xz"
xz_hash = "5555555555555555555555555555555555555555555555555555555555555555"

[pkg.rust-std.target.x86_64-unknown-linux-gnu]
available = true
xz_url = "https://static.rust-lang.org/dist/2026-03-05/rust-std-1.94.0-x86_64-unknown-linux-gnu.tar.xz"
xz_hash = "dd33653107c36e040082050d9e547e64dac5b456ba74069430d838c00c189a05"

[pkg.rustc.target.x86_64-unknown-linux-gnu]
available = true
xz_url = "https://static.rust-lang.org/dist/2026-03-05/rustc-1.94.0-x86_64-unknown-linux-gnu.tar.xz"
xz_hash = "31a0d3ac9383dfdeb4fce86eeed5ade3230131c635264c0eab7252dbf235f28e"

[profiles]
minimal = ["rustc", "cargo", "rust-std", "rust-mingw"]
default = ["rustc", "cargo", "rust-std", "rust-mingw", "rust-docs", "rustfmt-preview", "clippy-preview"]

[renames.clippy]
to = "clippy-preview"
"#;

    const HOST: &str = "x86_64-unknown-linux-gnu";

    /// As [`Pinned::dist`] would make it of [`MANIFEST`]
    pub(crate) fn dist(components: &[&str]) -> Dist {
        let components: Vec<_> = components.iter().map(ToString::to_string).collect();
        dist_of(MANIFEST, &components).unwrap()
    }

    /// Archives of what tests ask for: the minimal profile, `clippy`, `rustfmt` and `rust-src`,
    /// for every triple tests name
    pub(crate) fn faked() -> Dist {
        let triples = [
            "aarch64-apple-darwin",
            "aarch64-unknown-linux-gnu",
            "aarch64-unknown-linux-musl",
            "armv7-unknown-linux-musleabihf",
            "riscv64gc-unknown-linux-gnu",
            "wasm32-unknown-unknown",
            "x86_64-unknown-linux-gnu",
        ];
        let tarball = |name: &str, triple: &str| {
            let path = format!("2026-03-05/{name}-1.94.0-{triple}.tar.xz");
            (triple.to_owned(), (path, "0".repeat(64)))
        };
        let mut pkgs: BTreeMap<_, _> = [
            ("cargo", "cargo"),
            ("clippy-preview", "clippy"),
            ("rust-std", "rust-std"),
            ("rustc", "rustc"),
            ("rustfmt-preview", "rustfmt"),
        ]
        .into_iter()
        .map(|(pkg, name)| (pkg.to_owned(), triples.map(|t| tarball(name, t)).into()))
        .collect();
        let src =
            ("*".to_owned(), ("2026-03-05/rust-src-1.94.0.tar.xz".to_owned(), "0".repeat(64)));
        let _ = pkgs.insert("rust-src".to_owned(), [src].into());
        Dist {
            minimal: ["rustc", "cargo", "rust-std"].map(ToOwned::to_owned).into(),
            renames: [("clippy", "clippy-preview"), ("rustfmt", "rustfmt-preview")]
                .map(|(from, to)| (from.to_owned(), to.to_owned()))
                .into(),
            pkgs,
        }
    }

    fn names(tarballs: Vec<Tarball>) -> Vec<String> {
        tarballs.into_iter().map(|t| format!("{} {}", t.name(), t.dir())).collect()
    }

    #[test]
    fn keeps_what_may_get_installed() {
        let d = dist(&["clippy"]);
        assert_eq!(d.minimal, ["rustc", "cargo", "rust-std", "rust-mingw"]);
        assert_eq!(
            d.pkgs.keys().collect::<Vec<_>>(),
            ["cargo", "clippy-preview", "rust-mingw", "rust-std", "rustc"]
        );
        assert_eq!(d.pkgs["rust-std"].len(), 2, "every target's std");
    }

    #[test]
    fn the_minimal_profile_skips_what_isnt_available() {
        let tarballs = dist(&[]).tarballs(HOST, &[], None).unwrap();
        assert_eq!(
            names(tarballs),
            [
                "cargo-x86_64-unknown-linux-gnu cargo-1.94.0-x86_64-unknown-linux-gnu",
                "rust-std-x86_64-unknown-linux-gnu rust-std-1.94.0-x86_64-unknown-linux-gnu",
                "rustc-x86_64-unknown-linux-gnu rustc-1.94.0-x86_64-unknown-linux-gnu",
            ]
        );
    }

    #[test]
    fn components_by_any_name_and_targets() {
        let components = ["clippy".to_owned(), "rust-src".to_owned()];
        let d = dist(&["clippy", "rust-src"]);
        let tarballs = d.tarballs(HOST, &components, Some("wasm32-unknown-unknown")).unwrap();
        assert_eq!(
            names(tarballs),
            [
                "cargo-x86_64-unknown-linux-gnu cargo-1.94.0-x86_64-unknown-linux-gnu",
                "clippy-preview-x86_64-unknown-linux-gnu clippy-1.94.0-x86_64-unknown-linux-gnu",
                "rust-src rust-src-1.94.0",
                "rust-std-wasm32-unknown-unknown rust-std-1.94.0-wasm32-unknown-unknown",
                "rust-std-x86_64-unknown-linux-gnu rust-std-1.94.0-x86_64-unknown-linux-gnu",
                "rustc-x86_64-unknown-linux-gnu rustc-1.94.0-x86_64-unknown-linux-gnu",
            ]
        );
        let err = d.tarballs(HOST, &[], Some("riscv64gc-unknown-linux-gnu")).unwrap_err();
        assert!(err.to_string().contains("No package \"rust-std\" for riscv64gc"), "{err}");
    }
}
