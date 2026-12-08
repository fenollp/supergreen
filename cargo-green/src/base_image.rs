use std::{
    hash::{Hash, Hasher},
    io::ErrorKind,
    sync::LazyLock,
};

use anyhow::{Result, bail};
use camino::{Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};
use siphasher::sip::SipHasher13;
use url::Url;

use crate::{
    add::{Add, apt::Debs, is_alpine},
    challenges::Answers,
    dirs::{Paths, replace_tokens},
    doctor::SETUP,
    green::Green,
    image_uri::ImageUri,
    rustup::{Dist, Pinned, dist_block, install_block},
    stage::{Script, Stage},
    sys::fs,
};

pub(crate) const CARGO_HOME: &str = "/usr/local/cargo";
pub(crate) const RUSTUP_HOME: &str = "/usr/local/rustup";

/// Default base image: `docker-image://docker.io/library/debian:trixie-slim`
pub(crate) static BASE_IMAGE: LazyLock<ImageUri> =
    LazyLock::new(|| ImageUri::std("debian:trixie-slim"));

/// Default base image, pre-locked (on 2026-04-28)
pub(crate) static BASE_IMAGE_LOCKED: LazyLock<ImageUri> = LazyLock::new(|| {
    BASE_IMAGE.lock("sha256:cedb1ef40439206b673ee8b33a46a03a0c9fa90bf3732f54704f99cb061d2c5a")
});

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub(crate) struct BaseImage {
    #[doc = envdocs!(CARGOGREEN_BASE_IMAGE)]
    #[serde(rename = "base-image")]
    pub(crate) image: ImageUri,

    /// The toolchain bases install, for wrappers to make the bases of other targets too
    ///
    /// Cannot be set through environment variables nor TOML
    #[doc(hidden)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) toolchain: Option<Pinned>,

    /// The toolchain's archives, pinned: bases need them
    ///
    /// Cannot be set through environment variables nor TOML
    #[doc(hidden)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dist: Option<Dist>,

    /// Where the toolchain's archives get fetched from, unless [`crate::rustup::DIST_SERVER`]:
    /// the user's `$RUSTUP_DIST_SERVER` (e.g. a mirror), handed to builds as a `--build-arg` (see
    /// [`crate::rustup::dist_block`]). Not passed on to builds' environments.
    ///
    /// Cannot be set through environment variables nor TOML
    #[doc(hidden)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "dist-server")]
    pub(crate) dist_server: Option<Url>,

    /// The OS packages bases install, pinned (see [`crate::add::apt`]): without them, apt installs
    /// whatever is current
    ///
    /// Cannot be set through environment variables nor TOML
    #[doc(hidden)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) debs: Option<Debs>,

    /// Where bases install the toolchain, unless [`RUSTUP_HOME`]: the host's `$RUSTUP_HOME`,
    /// with experiment `norewrite` (`rustc` writes where std's sources are into what it builds)
    ///
    /// Cannot be set through environment variables nor TOML
    #[doc(hidden)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "rustup-home")]
    pub(crate) rustup_home: Option<Utf8PathBuf>,

    /// Builds' `$CARGO_HOME`, unless [`CARGO_HOME`]: the host's, with experiment `norewrite`
    /// (as rustup sets it for what `cargo` runs, e.g. build scripts)
    ///
    /// Cannot be set through environment variables nor TOML
    #[doc(hidden)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "cargo-home")]
    pub(crate) cargo_home: Option<Utf8PathBuf>,

    /// The base stage builds start from, computed from the above and friends
    ///
    /// Cannot be set through environment variables nor TOML
    #[doc(hidden)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "rust-base")]
    pub(crate) rust: Option<RustBase>,

    /// What the base's `rustc` answered to challenges, if they were asked (see
    /// [`crate::challenges`])
    ///
    /// Cannot be set through environment variables nor TOML
    #[doc(hidden)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) answers: Option<Answers>,
}

impl Default for BaseImage {
    fn default() -> Self {
        Self {
            image: BASE_IMAGE.clone(),
            toolchain: None,
            dist: None,
            dist_server: None,
            debs: None,
            rustup_home: None,
            cargo_home: None,
            rust: None,
            answers: None,
        }
    }
}

/// A computed Rust base stage, after the stages it needs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct RustBase {
    /// A base is usually 3 [`Script`]s, in this (Containerfile) order:
    /// * `rust-dist-<hex>`: `FROM scratch` plus the `ADD`s of the toolchain's archives (see
    ///   [`Dist`])
    /// * `debs-<hex>`: the `ADD`s of pinned packages (see [`Debs`]), otherwise `xx`: `FROM` the
    ///   xx image
    /// * `rust-<hex>`: the base itself, copying or mounting from both
    ///
    /// Those before the base get shared by the bases that need the same ones. And there are more
    /// of them when there are many packages (see [`Debs::stages`]).
    pub(crate) stages: Vec<Script>,
}

impl RustBase {
    /// The stage builds start `FROM`
    #[must_use]
    pub(crate) fn stage(&self) -> &Stage {
        &self.stages.last().expect("BUG: a Rust base without stages").stage
    }

    /// All its stages, as Containerfile text
    #[must_use]
    pub(crate) fn script(&self) -> String {
        self.stages.iter().map(|Script { script, .. }| format!("{script}\n")).collect()
    }
}

/// All that a Rust base stage is made of.
#[derive(Debug)]
pub(crate) struct RustBaseSpec {
    toolchain: String,
    host: String,
    image: ImageUri,
    components: Vec<String>,
    target: Option<String>,
    add: Add,
    debs: Option<Debs>,
    bitrepro: bool,
    dist: Option<Dist>,
    rustup_home: String,
    cargo_home: String,
}

/// The OS packages every Rust base installs
pub(crate) fn baseline() -> Add {
    Add {
        // From https://github.com/rust-lang/docker-rust/blob/d14e1ad7efeb270012b1a7e88fea699b1d1082f2/nightly/alpine3.20/Dockerfile
        apk: vec!["ca-certificates".to_owned(), "gcc".to_owned()],
        // From https://github.com/rust-lang/docker-rust/blob/d14e1ad7efeb270012b1a7e88fea699b1d1082f2/nightly/bullseye/slim/Dockerfile
        apt: vec!["ca-certificates".to_owned(), "gcc".to_owned(), "libc6-dev".to_owned()],
        ..Add::default()
    }
}

impl Green {
    /// The base with the host's std, and `target`'s too if given.
    pub(crate) fn make_rust_base(&self, target: Option<&str>) -> Result<RustBase> {
        self.rust_base_spec(target).make_block()
    }

    /// What the Rust base is made of, when building for `target`
    pub(crate) fn rust_base_spec(&self, target: Option<&str>) -> RustBaseSpec {
        let Pinned { name, host, .. } = self.base.toolchain.as_ref().expect("BUG: no toolchain");
        RustBaseSpec {
            toolchain: name.clone(),
            host: host.clone(),
            image: self.base.image.clone(),
            components: self.components.clone(),
            target: target.map(ToOwned::to_owned),
            add: baseline().union(&self.add),
            debs: self.base.debs.clone(),
            bitrepro: self.bitrepro(),
            dist: self.base.dist.clone(),
            rustup_home: self
                .base
                .rustup_home
                .as_ref()
                .map_or(RUSTUP_HOME, |home| home.as_str())
                .to_owned(),
            cargo_home: self
                .base
                .cargo_home
                .as_ref()
                .map_or(CARGO_HOME, |home| home.as_str())
                .to_owned(),
        }
    }
}

/// Names the base stage: bases that differ never share a name.
///
/// It is a hash of the text of the base and of the stages it `needs`, so anything that changes
/// them renames it (be it a setting, rustup's version or how we write stages). The base gets
/// hashed before it is named: as named [`UNNAMED`].
///
/// SipHash, as its output doesn't change from a release of Rust (or of ours) to the next,
/// unlike `std`'s `DefaultHasher`'s.
fn name_base(needs: &[Script], unnamed: &str) -> Stage {
    let mut hasher = SipHasher13::new();
    for Script { script, .. } in needs {
        script.hash(&mut hasher);
    }
    unnamed.hash(&mut hasher);
    Stage::rust(hasher.finish())
}

/// What the base stage is named while its name gets computed
const UNNAMED: &str = "rust";

impl RustBaseSpec {
    /// Produce a recipe for a Rust base image
    ///
    /// * <https://rust-lang.github.io/rustup/environment-variables.html>
    /// * <https://rust-lang.github.io/rustup/concepts/toolchains.html#toolchain-specification>
    pub(crate) fn make_block(&self) -> Result<RustBase> {
        let Self { toolchain, host, components, target, bitrepro, dist, .. } = self;
        let Some(dist) = dist else { bail!("BUG: toolchain {toolchain}'s archives aren't pinned") };
        let (needs, tarballs) = dist_block(dist, host, components, target.as_deref())?;
        let install = install_block(&needs.stage, &tarballs, &self.toolchain_dir(), *bitrepro);
        Ok(self.block(needs, &install))
    }

    /// Where the toolchain gets installed
    fn toolchain_dir(&self) -> String {
        format!("{}/toolchains/{}", self.rustup_home, self.toolchain)
    }

    /// The base, installing the toolchain with `install`, which needs the stage `needs`
    pub(crate) fn block(&self, needs: Script, install: &str) -> RustBase {
        let Self { toolchain, image, add, debs, bitrepro, rustup_home, cargo_home, .. } = self;
        let debs = debs.as_ref().filter(|_| !is_alpine(image));
        // TODO: multiplatformify (using auto ARG.s?)

        // https://scribe.rip/com/better-programming/cross-compiling-rust-from-mac-to-linux-7fad5a454ab1
        // https://github.com/rust-cross/cargo-zigbuild/blob/f36f2f23c169937b680a963595e5002cf79f1cc8/src/zig.rs#L879
        // https://github.com/cross-rs/cross/pkgs/container/armv7-unknown-linux-musleabihf/68145882?tag=0.2.5
        // https://github.com/cross-rs/cross/blob/v0.2.5/docker/Dockerfile.armv7-unknown-linux-musleabihf
        // https://github.com/cross-rs/cross/wiki/Contributing#how-cross-works

        // Rewrite host cargo/rustc so the base_image ones can be used
        // Also, propagate RUSTUP_TOOLCHAIN so Rustup skips looking for rust-toolchain.toml
        //   If you are trying to install a package that requires a specific nightly feature or a very new stable version,
        //   you must ensure your active toolchain meets those requirements before running the install command.
        //   Cargo won't auto-switch for you based on the dependency tree.

        let toolchain_dir = self.toolchain_dir();
        let base_block = |stage: &str| {
            format!(
                r#"
FROM --platform=$BUILDPLATFORM {base} AS {stage}
SHELL {shell:?}
{packages}ENV       CARGO_HOME={cargo_home} \
         RUSTUP_HOME={rustup_home} \
    RUSTUP_TOOLCHAIN={toolchain} \
               CARGO={toolchain_dir}/bin/cargo \
               RUSTC={toolchain_dir}/bin/rustc \
                PATH={cargo_home}/bin:$PATH
{install}
"#,
                packages = add.as_block(image, debs, *bitrepro),
                install = install.trim(),
                shell = ["/bin/sh", "-eux", "-c"],
                base = image.noscheme(),
            )
            .trim()
            .to_owned()
        };

        // have buildkit call rustc with `--target $(adapted $TARGETPLATFORM)`, if not given `--target`
        // `adapted` translates buildkit platform format to rustc's
        //
        // maybe that's too naive
        //   do more research with `cargo cross`
        //
        // Use https://github.com/search?q=repo%3Across-rs/cross%20path%3Adockerfile&type=code images as auto base image?
        //
        // osx https://github.com/tonistiigi/xx?tab=readme-ov-file#external-sdk-support
        //
        // https://github.com/tonistiigi/xx?tab=readme-ov-file#rust
        // xx-cargo
        //
        // RUN apk add clang lld
        // ARG TARGETPLATFORM
        // RUN cargo build --target=$(xx-cargo --print-target-triple) --release --target-dir ./build && \
        //     xx-verify ./build/$(xx-cargo --print-target-triple)/release/hello_cargo

        // Pinned packages install without xx
        let packages = match debs {
            Some(debs) => debs.stages(),
            None => add.xx().into_iter().collect(),
        };
        let mut stages: Vec<_> = [needs].into_iter().chain(packages).collect();
        let stage = name_base(&stages, &base_block(UNNAMED));
        let script = base_block(&stage);
        stages.push(Script { stage, script });
        RustBase { stages }
    }
}

impl Paths {
    pub(crate) fn rewrite_cargo_home(&self, path: &str) -> String {
        if self.norewrite {
            return path.to_owned();
        }
        path.replace(CARGO_HOME, "$CARGO_HOME").replace(self.cargo_home.as_str(), "$CARGO_HOME")
    }

    pub(crate) fn un_rewrite_cargo_home(&self, txt: &str) -> String {
        if self.norewrite {
            return txt.to_owned();
        }
        replace_tokens(txt, CARGO_HOME, self.cargo_home.as_str(), false)
    }
}

pub(crate) fn rewrite_rustup_home(val: &str) -> String {
    let val = val.replacen(RUSTUP_HOME, "$RUSTUP_HOME", 1);
    const DIR: &str = ".rustup";
    if let Some(pos) = val.find(DIR) {
        return "$RUSTUP_HOME".to_owned() + &val[(pos + DIR.len())..];
    }
    val
}

impl Paths {
    /// Within the guest runner, [CARGO_HOME] is always `/usr/local/cargo`. The files the runner
    /// produces contains this guest path that can't all be rewritten. Text gets rewritten (STDIO
    /// and `.d` files). Binary artifacts (rlib, rmeta, executables) can't be edited.
    /// The link makes those paths lead to real files on the host.
    pub(crate) fn setup(&self) -> Result<()> {
        let _ = fs().create_dir_all(&self.cargo_home);

        let (guest, host) = (Utf8Path::new(CARGO_HOME), &self.cargo_home);
        if !fs().exists(guest) {
            eprintln!("Execute the following commands, or pipe them with: `{SETUP}`");
            eprintln!();
            let cmd = format!("ln -s {host} {guest}");
            println!("{cmd}");
            eprintln!();
            if let Err(e) = fs().symlink_dir(host, guest)
                && e.kind() != ErrorKind::AlreadyExists
            {
                bail!(
                    "Trying to ensure guest $CARGO_HOME is followable from host, but:
Could not `{cmd}`:
    {e}

Please try:
    {SETUP}
"
                )
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod guest_link {
    use anyhow::Result;

    use super::Paths;
    use crate::sys::{Fs, Sys, fake::FakeFs};

    fn paths() -> Paths {
        Paths { cargo_home: "/home/u/.cargo".into(), ..Default::default() }
    }

    #[test]
    fn cannot_be_made_without_root_and_we_say_how() {
        let fs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        fs.readonly("/usr/local");

        let err = paths().setup().unwrap_err().to_string();
        assert!(err.contains("Could not `ln -s /home/u/.cargo /usr/local/cargo`"), "{err}");
        assert!(err.contains("supergreen setup"), "{err}");
        assert!(!fs.exists("/usr/local/cargo".into()));
    }

    #[test]
    fn gets_made_when_allowed() -> Result<()> {
        let fs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });

        paths().setup()?;
        assert_eq!(fs.read_link("/usr/local/cargo".into())?, "/home/u/.cargo");
        Ok(())
    }
}

#[cfg(test)]
mod duplo {
    use super::{Add, BASE_IMAGE_LOCKED, BaseImage, RustBase};
    use crate::{green::Green, image_uri::ImageUri, rustup::Pinned};

    const STABLE: &str = "1.94.0-x86_64-unknown-linux-gnu";

    fn block(components: &[&str], target: Option<&str>, add: Add) -> RustBase {
        block_with(components, target, add, false)
    }

    fn block_with(components: &[&str], target: Option<&str>, add: Add, bitrepro: bool) -> RustBase {
        block_atop(BASE_IMAGE_LOCKED.clone(), components, target, add, bitrepro)
    }

    fn block_atop(
        image: ImageUri,
        components: &[&str],
        target: Option<&str>,
        add: Add,
        bitrepro: bool,
    ) -> RustBase {
        let toolchain = Some(Pinned::parse(STABLE).unwrap());
        let green = Green {
            base: BaseImage {
                image,
                toolchain,
                dist: Some(crate::rustup::faked()),
                ..Default::default()
            },
            components: components.iter().map(ToString::to_string).collect(),
            add,
            experiment: if bitrepro { vec!["bitrepro".to_owned()] } else { vec![] },
            ..Default::default()
        };
        green.make_rust_base(target).unwrap()
    }

    #[test]
    fn pinned_archives_install_without_rustup() {
        let green = Green {
            base: BaseImage {
                toolchain: Some(Pinned::parse(STABLE).unwrap()),
                dist: Some(crate::rustup::dist(&["clippy", "rust-src"])),
                ..Default::default()
            },
            components: vec!["clippy".to_owned(), "rust-src".to_owned()],
            ..Default::default()
        };
        let base = green.make_rust_base(None).unwrap();
        assert_eq!(base.stages[0].stage.to_string(), "rust-dist-6c15653a50c5108c");
        assert_snapshots_eq!(
            base.script(),
            snapbox::str![[r#"
FROM scratch AS rust-dist-6c15653a50c5108c
ARG RUSTUP_DIST_SERVER
ADD --link --unpack --checksum=sha256:8e17624f3de39e079845bfb25ed15a042f4b50ceca78e37c56c4b9b15949b9f7 $RUSTUP_DIST_SERVER/dist/2026-03-05/cargo-1.94.0-x86_64-unknown-linux-gnu.tar.xz /
ADD --link --unpack --checksum=sha256:1111111111111111111111111111111111111111111111111111111111111111 $RUSTUP_DIST_SERVER/dist/2026-03-05/clippy-1.94.0-x86_64-unknown-linux-gnu.tar.xz /
ADD --link --unpack --checksum=sha256:4444444444444444444444444444444444444444444444444444444444444444 $RUSTUP_DIST_SERVER/dist/2026-03-05/rust-src-1.94.0.tar.xz /
ADD --link --unpack --checksum=sha256:dd33653107c36e040082050d9e547e64dac5b456ba74069430d838c00c189a05 $RUSTUP_DIST_SERVER/dist/2026-03-05/rust-std-1.94.0-x86_64-unknown-linux-gnu.tar.xz /
...
ENV       CARGO_HOME=/usr/local/cargo \
         RUSTUP_HOME=/usr/local/rustup \
    RUSTUP_TOOLCHAIN=1.94.0-x86_64-unknown-linux-gnu \
               CARGO=/usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/bin/cargo \
               RUSTC=/usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/bin/rustc \
                PATH=/usr/local/cargo/bin:$PATH
COPY --link --from=rust-dist-6c15653a50c5108c --chmod=a+w --exclude=manifest.in /cargo-1.94.0-x86_64-unknown-linux-gnu/cargo* /usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/
COPY --link --from=rust-dist-6c15653a50c5108c --chmod=a+w /cargo-1.94.0-x86_64-unknown-linux-gnu/cargo*/manifest.in /usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/lib/rustlib/manifest-cargo-x86_64-unknown-linux-gnu
COPY --link --from=rust-dist-6c15653a50c5108c --chmod=a+w --exclude=manifest.in /clippy-1.94.0-x86_64-unknown-linux-gnu/clippy-preview* /usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/
COPY --link --from=rust-dist-6c15653a50c5108c --chmod=a+w /clippy-1.94.0-x86_64-unknown-linux-gnu/clippy-preview*/manifest.in /usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/lib/rustlib/manifest-clippy-preview-x86_64-unknown-linux-gnu
COPY --link --from=rust-dist-6c15653a50c5108c --chmod=a+w --exclude=manifest.in /rust-src-1.94.0/rust-src* /usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/
COPY --link --from=rust-dist-6c15653a50c5108c --chmod=a+w /rust-src-1.94.0/rust-src*/manifest.in /usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/lib/rustlib/manifest-rust-src
COPY --link --from=rust-dist-6c15653a50c5108c --chmod=a+w --exclude=manifest.in /rust-std-1.94.0-x86_64-unknown-linux-gnu/rust-std* /usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/
COPY --link --from=rust-dist-6c15653a50c5108c --chmod=a+w /rust-std-1.94.0-x86_64-unknown-linux-gnu/rust-std*/manifest.in /usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/lib/rustlib/manifest-rust-std-x86_64-unknown-linux-gnu
COPY --link --from=rust-dist-6c15653a50c5108c --chmod=a+w --exclude=manifest.in /rustc-1.94.0-x86_64-unknown-linux-gnu/rustc* /usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/
COPY --link --from=rust-dist-6c15653a50c5108c --chmod=a+w /rustc-1.94.0-x86_64-unknown-linux-gnu/rustc*/manifest.in /usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/lib/rustlib/manifest-rustc-x86_64-unknown-linux-gnu
RUN --network=none <<'EOR'
cd /usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/lib/rustlib
printf '%s\n' \
  cargo-x86_64-unknown-linux-gnu \
  clippy-preview-x86_64-unknown-linux-gnu \
  rust-src \
  rust-std-x86_64-unknown-linux-gnu \
  rustc-x86_64-unknown-linux-gnu >components
printf 3 >rust-installer-version
cat >multirust-config.toml <<'EOF'
config_version = "1"

[[components]]
pkg = "cargo"
target = "x86_64-unknown-linux-gnu"
is_extension = false

[[components]]
pkg = "clippy-preview"
target = "x86_64-unknown-linux-gnu"
is_extension = false

[[components]]
pkg = "rust-src"
target = "*"
is_extension = false

[[components]]
pkg = "rust-std"
target = "x86_64-unknown-linux-gnu"
is_extension = false

[[components]]
pkg = "rustc"
target = "x86_64-unknown-linux-gnu"
is_extension = false
EOF
chmod a+w components rust-installer-version multirust-config.toml
cd ../..
dirs=$(sed -n 's|^dir:||p' lib/rustlib/manifest-*)
find . -mindepth 1 -type d -empty | while IFS= read -r d; do
  d=${d#./}
  for dir in $dirs; do case "$d/" in "$dir"/*) continue 2;; esac; done
  rmdir -p --ignore-fail-on-non-empty "$d"
done
mkdir -p $CARGO_HOME/bin
ln -s /usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/bin/* $CARGO_HOME/bin/
chmod a+w $RUSTUP_HOME $RUSTUP_HOME/toolchains . $CARGO_HOME $CARGO_HOME/bin
find $RUSTUP_HOME $CARGO_HOME -newer bin/cargo -exec touch --no-dereference -r bin/cargo {} +
touch -r bin/cargo ${RUSTUP_HOME%/*} ${CARGO_HOME%/*}
EOR

"#]]
        );
    }

    #[test]
    fn components_and_a_cross_target() {
        let target = "armv7-unknown-linux-musleabihf";
        let block = block(&["clippy", "rustfmt"], Some(target), Add::default()).script();
        for archive in [
            "clippy-1.94.0-x86_64-unknown-linux-gnu",
            "rustfmt-1.94.0-x86_64-unknown-linux-gnu",
            &format!("rust-std-1.94.0-{target}"),
        ] {
            let patt = format!("/dist/2026-03-05/{archive}.tar.xz /\n");
            assert!(block.contains(&patt), "no {patt} in {block}");
        }
    }

    #[test]
    fn bases_that_differ_are_named_differently() {
        let host = block(&[], None, Add::default()).stage().clone();
        assert_eq!(&host, block(&[], None, Add::default()).stage());
        for other in [
            block(&[], Some("armv7-unknown-linux-musleabihf"), Add::default()),
            block(&["clippy"], None, Add::default()),
            block(&[], None, Add { apt: vec!["libssl-dev".into()], ..Add::default() }),
            block_with(&[], None, Add::default(), true),
        ] {
            assert_ne!(other.stage(), &host, "{}", other.script());
        }
    }

    /// Stages are told apart by name: those the bases share are the very same.
    #[test]
    fn bases_share_their_common_stages() {
        let host = block(&[], None, Add::default());
        let arm = block(&[], Some("armv7-unknown-linux-musleabihf"), Add::default());
        let names =
            |base: &RustBase| base.stages.iter().map(|s| s.stage.to_string()).collect::<Vec<_>>();
        let (host_names, arm_names) = (names(&host), names(&arm));
        assert!(host_names[0].starts_with("rust-dist-"), "{host_names:?}");
        assert_eq!(host_names[1], "xx");
        assert_eq!(host.stages[1], arm.stages[1]);
        assert_ne!(host_names[0], arm_names[0], "arm needs its std's archive too");
        assert_ne!(host_names[2], arm_names[2]);
    }

    #[test]
    fn extra_packages_extend_the_baseline() {
        let add = || Add {
            apt: vec!["libssl-dev".into()],
            apk: vec!["openssl-dev".into()],
            ..Add::default()
        };

        let block = block(&[], None, add()).script();
        assert!(block.contains("ca-certificates gcc libc6-dev libssl-dev\n"), "in {block}");
        assert!(!block.contains("apk add"), "in {block}");

        let alpine = ImageUri::std("alpine:3.22");
        let block = block_atop(alpine, &[], None, add(), false).script();
        assert!(
            block.contains("xx-apk add --no-cache ca-certificates gcc openssl-dev\n"),
            "in {block}"
        );
        assert!(!block.contains("apt-get update"), "in {block}");
    }

    #[test]
    fn baseline_packages_are_never_optional() {
        let made = block(&[], None, Add::default());

        let block = made.script();
        assert!(block.contains("AS xx\n"), "in {}", block);
        assert!(block.contains("ca-certificates gcc libc6-dev"), "in {block}");
    }
}

#[cfg(test)]
mod a_rewrite_and_a_block_walk_into_a_bar {
    use super::{BASE_IMAGE_LOCKED, BaseImage, Paths, rewrite_rustup_home};
    use crate::{green::Green, rustup::Pinned};

    #[test]
    fn test_rewrite_rustup_home() {
        use crate::all_our_envs::RUSTUP_TOOLCHAIN;
        assert_eq!(
            format!("$RUSTUP_HOME/toolchains/{RUSTUP_TOOLCHAIN}/bin/rustdoc"),
            rewrite_rustup_home(&format!(
                "/home/runner/.rustup/toolchains/{RUSTUP_TOOLCHAIN}/bin/rustdoc"
            ))
        );
    }

    #[test]
    fn every_cargo_home_path_is_rewritten() {
        let paths = Paths { cargo_home: "/a/.cargo".into(), ..Default::default() };
        assert_eq!(
            paths.rewrite_cargo_home("/a/.cargo/x /a/.cargo/y"),
            "$CARGO_HOME/x $CARGO_HOME/y"
        );
    }

    #[test_case::test_matrix(["1.80.0-x86_64-unknown-linux-gnu", "nightly-2025-09-14-aarch64-apple-darwin"])]
    fn base_make_block(toolchain: &str) {
        let base_image = BASE_IMAGE_LOCKED.clone();
        let toolchain = Pinned::parse(toolchain).unwrap();
        let base = BaseImage {
            image: base_image.clone(),
            toolchain: Some(toolchain.clone()),
            dist: Some(crate::rustup::faked()),
            dist_server: None,
            debs: None,
            rustup_home: None,
            cargo_home: None,
            rust: None,
            answers: None,
        };
        let green = Green { base, ..Default::default() };
        let res = green.make_rust_base(None).unwrap();
        let script = res.script();
        assert!(
            script.contains(&format!(" {} AS {}\n", base_image.noscheme(), res.stage())),
            "In {script}"
        );
    }
}

#[cfg(test)]
mod norewrite_homes {
    use super::BaseImage;
    use crate::{green::Green, rustup::Pinned};

    #[test]
    fn bases_get_the_host_s() {
        let toolchain = Some(Pinned::parse("1.99.0-x86_64-unknown-linux-gnu").unwrap());
        let base = BaseImage {
            toolchain,
            dist: Some(crate::rustup::faked()),
            rustup_home: Some("/h/.rustup".into()),
            cargo_home: Some("/h/.cargo".into()),
            ..Default::default()
        };
        let script = Green { base, ..Default::default() }.make_rust_base(None).unwrap();
        let script = script.script();
        for set in [
            "ENV       CARGO_HOME=/h/.cargo \\\n",
            "         RUSTUP_HOME=/h/.rustup \\\n",
            "               RUSTC=/h/.rustup/toolchains/1.99.0-x86_64-unknown-linux-gnu/bin/rustc",
            "                PATH=/h/.cargo/bin:$PATH\n",
        ] {
            assert!(script.contains(set), "{set:?} in {script}");
        }
    }
}

#[cfg(test)]
mod same_ingredients_same_name {
    use test_case::test_case;

    use super::{Add, BaseImage};
    use crate::{green::Green, image_uri::ImageUri, rustup::Pinned};

    const ARM: &str = "aarch64-unknown-linux-gnu";

    /// The values these assert on change whenever the way bases get named does: be it the hash
    /// function, how `std` feeds it, or the text of every base.
    #[test_case(&[], None, &[], false => "rust-548bc4362232b1e5"; "bare")]
    #[test_case(&["clippy"], None, &[], false => "rust-34fe28c85681d79d"; "a component")]
    #[test_case(&[], Some(ARM), &[], false => "rust-68d6ab7352ad34ca"; "a target")]
    #[test_case(&[], None, &["libssl-dev"], false => "rust-2522879580966685"; "a package")]
    #[test_case(&[], None, &[], true => "rust-7cd5e5da18d57478"; "bitrepro")]
    fn stage(components: &[&str], target: Option<&str>, apt: &[&str], bitrepro: bool) -> String {
        let owned = |xs: &[&str]| xs.iter().map(ToString::to_string).collect::<Vec<_>>();
        let toolchain = Some(Pinned::parse("1.99.0-x86_64-unknown-linux-gnu").unwrap());
        let image = ImageUri::std("debian:trixie-slim");
        let green = Green {
            base: BaseImage {
                image,
                toolchain,
                dist: Some(crate::rustup::faked()),
                ..Default::default()
            },
            components: owned(components),
            add: Add { apt: owned(apt), ..Add::default() },
            experiment: if bitrepro { vec!["bitrepro".to_owned()] } else { vec![] },
            ..Default::default()
        };
        green.make_rust_base(target).unwrap().stage().to_string()
    }
}

#[cfg(test)]
mod reaches_wrappers {
    use anyhow::Result;

    use super::BaseImage;
    use crate::{green::Green, rustup::Pinned};

    #[test]
    fn with_its_computed_fields() -> Result<()> {
        let toolchain = Some(Pinned::parse("1.99.0-x86_64-unknown-linux-gnu")?);
        let mut green = Green {
            base: BaseImage { toolchain, dist: Some(crate::rustup::faked()), ..Default::default() },
            ..Default::default()
        };
        green.base.rust = Some(green.make_rust_base(None)?);
        let read: Green = serde_json::from_str(&serde_json::to_string(&green)?)?;
        assert_eq!(read.base, green.base);
        assert!(read.base.toolchain.is_some() && read.base.rust.is_some());
        Ok(())
    }
}
