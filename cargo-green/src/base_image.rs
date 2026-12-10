use std::{
    hash::{Hash, Hasher},
    io::ErrorKind,
    sync::LazyLock,
};

use anyhow::{Result, bail};
use camino::Utf8Path;
use serde::{Deserialize, Serialize};
use siphasher::sip::SipHasher13;

use crate::{
    REPO,
    add::{Add, apt::Debs, is_alpine, timestamp_what_run_changed},
    dirs::{Paths, replace_tokens},
    doctor::SETUP,
    green::Green,
    image_uri::ImageUri,
    rustup::{CHECKSUMS, Pinned, VERSION},
    stage::{Script, Stage},
    sys::fs,
};

pub(crate) const CARGO_HOME: &str = "/usr/local/cargo";
const RUSTUP_HOME: &str = "/usr/local/rustup";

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

    /// The OS packages bases install, pinned (see [`crate::add::apt`]): without them, apt installs
    /// whatever is current
    ///
    /// Cannot be set through environment variables nor TOML
    #[doc(hidden)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) debs: Option<Debs>,

    /// The base stage builds start from, computed from the above and friends
    ///
    /// Cannot be set through environment variables nor TOML
    #[doc(hidden)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "rust-base")]
    pub(crate) rust: Option<RustBase>,
}

impl Default for BaseImage {
    fn default() -> Self {
        Self { image: BASE_IMAGE.clone(), toolchain: None, debs: None, rust: None }
    }
}

/// A computed Rust base stage, after the stages it needs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct RustBase {
    /// A base is always 3 [`Script`]s, in this (Containerfile) order:
    /// * `rustup-<toolchain>`: `FROM scratch` plus the `ADD` of `rustup-init`
    /// * `xx`: `FROM` the xx image, otherwise `debs-<hex>`: the `ADD`s of pinned packages (see
    ///   [`Debs`])
    /// * `rust-<hex>`: the base itself, mounting from both
    ///
    /// The first two are shared by bases alike.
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
}

/// The OS packages every Rust base installs
pub(crate) fn baseline() -> Add {
    Add {
        // From https://github.com/rust-lang/docker-rust/blob/d14e1ad7efeb270012b1a7e88fea699b1d1082f2/nightly/alpine3.20/Dockerfile
        apk: vec!["ca-certificates".to_owned(), "gcc".to_owned()],
        // From https://github.com/rust-lang/docker-rust/blob/d14e1ad7efeb270012b1a7e88fea699b1d1082f2/nightly/bullseye/slim/Dockerfile
        apt: vec!["ca-certificates".to_owned(), "gcc".to_owned(), "libc6-dev".to_owned()],
    }
}

impl Green {
    /// The base with the host's std, and `target`'s too if given.
    pub(crate) fn make_rust_base(&self, target: Option<&str>) -> Result<RustBase> {
        self.rust_base_spec(target).make_block()
    }

    /// What the Rust base is made of, when building for `target`
    fn rust_base_spec(&self, target: Option<&str>) -> RustBaseSpec {
        let Pinned { name, host } = self.base.toolchain.as_ref().expect("BUG: no toolchain");
        RustBaseSpec {
            toolchain: name.clone(),
            host: host.clone(),
            image: self.base.image.clone(),
            components: self.components.clone(),
            target: target.map(ToOwned::to_owned),
            add: baseline().union(&self.add),
            debs: self.base.debs.clone(),
            bitrepro: self.bitrepro(),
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
        let Self { toolchain, host, image, components, target, add, debs, bitrepro } = self;
        let debs = debs.as_ref().filter(|_| !is_alpine(image));
        // TODO: multiplatformify (using auto ARG.s?)

        let Some(checksum) = CHECKSUMS.get(host) else {
            bail!("Unhandled rustup host {host:?} please report to {REPO}")
        };

        let components = if !components.is_empty() {
            format!(" --component {}", components.join(","))
        } else {
            "".to_owned()
        };

        // https://scribe.rip/com/better-programming/cross-compiling-rust-from-mac-to-linux-7fad5a454ab1
        // https://github.com/rust-cross/cargo-zigbuild/blob/f36f2f23c169937b680a963595e5002cf79f1cc8/src/zig.rs#L879
        // https://github.com/cross-rs/cross/pkgs/container/armv7-unknown-linux-musleabihf/68145882?tag=0.2.5
        // https://github.com/cross-rs/cross/blob/v0.2.5/docker/Dockerfile.armv7-unknown-linux-musleabihf
        // https://github.com/cross-rs/cross/wiki/Contributing#how-cross-works

        let target = target.as_ref().map(|t| format!(" --target {t}")).unwrap_or_default();

        // Rewrite host cargo/rustc so the base_image ones can be used
        // Also, propagate RUSTUP_TOOLCHAIN so Rustup skips looking for rust-toolchain.toml
        //   If you are trying to install a package that requires a specific nightly feature or a very new stable version,
        //   you must ensure your active toolchain meets those requirements before running the install command.
        //   Cargo won't auto-switch for you based on the dependency tree.

        let rustup = Stage::rustup(toolchain)?;
        let rustup_block = format!(
            r#"
FROM scratch AS {rustup}
ADD --chmod=u+x --checksum=sha256:{checksum} \
  https://static.rust-lang.org/rustup/archive/{VERSION}/{host}/rustup-init /rustup-init
"#
        );
        let base_block = |stage: &str| {
            format!(
                r#"
FROM --platform=$BUILDPLATFORM {base} AS {stage}
SHELL {shell:?}
{packages}ENV       CARGO_HOME={CARGO_HOME} \
         RUSTUP_HOME={RUSTUP_HOME} \
    RUSTUP_TOOLCHAIN={toolchain} \
               CARGO={RUSTUP_HOME}/toolchains/{toolchain}/bin/cargo \
               RUSTC={RUSTUP_HOME}/toolchains/{toolchain}/bin/rustc \
                PATH={CARGO_HOME}/bin:$PATH
RUN \
  --mount=from={rustup},source=/rustup-init,dst=/rustup-init \
  <<'EOR'
/rustup-init --verbose -y --no-modify-path --profile minimal --default-toolchain {toolchain} --default-host {host}{target}{components}
chmod -R a+w $RUSTUP_HOME $CARGO_HOME
{sorted_components}{timestamp}EOR
"#,
                packages = add.as_block(image, debs, *bitrepro),
                sorted_components = sort_components(*bitrepro),
                timestamp = timestamp_what_run_changed(*bitrepro),
                shell = ["/bin/sh", "-eux", "-c"],
                base = image.noscheme(),
            )
            .trim()
            .to_owned()
        };
        // NOTE: rustup-init requires network TODO: turn rustup-init calls into ADDs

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

        // TODO: find a way to install packages without requiring Network (ie using only ADDs)
        // TODO: lock distro packages we install, somehow.
        //   https://github.com/reproducible-containers/repro-sources-list.sh
        //   https://github.com/reproducible-containers/repro-pkg-cache
        //   https://github.com/reproducible-containers/repro-get

        let rustup = Script { stage: rustup.clone(), script: rustup_block.trim().to_owned() };
        // Pinned packages install without xx
        let packages = match debs {
            Some(debs) => Some(debs.stage()),
            None => add.xx(),
        };
        let mut stages: Vec<_> = [rustup].into_iter().chain(packages).collect();
        let stage = name_base(&stages, &base_block(UNNAMED));
        let script = base_block(&stage);
        stages.push(Script { stage, script });
        Ok(RustBase { stages })
    }
}

/// `rustup` installs components concurrently, listing them in download-order.
///
/// See (closed) [fix(dist): write lib/rustlib/components in sorted order](https://github.com/rust-lang/rustup/pull/5199)
fn sort_components(bitrepro: bool) -> &'static str {
    if bitrepro {
        "for f in $RUSTUP_HOME/toolchains/*/lib/rustlib/components; do sort -o \"$f\" \"$f\"; done\n"
    } else {
        ""
    }
}

impl Paths {
    pub(crate) fn rewrite_cargo_home(&self, path: &str) -> String {
        path.replace(CARGO_HOME, "$CARGO_HOME").replace(self.cargo_home.as_str(), "$CARGO_HOME")
    }

    pub(crate) fn un_rewrite_cargo_home(&self, txt: &str) -> String {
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
            base: BaseImage { image, toolchain, ..Default::default() },
            components: components.iter().map(ToString::to_string).collect(),
            add,
            experiment: if bitrepro { vec!["bitrepro".to_owned()] } else { vec![] },
            ..Default::default()
        };
        green.make_rust_base(target).unwrap()
    }

    #[test]
    fn the_default_toolchain_stage() {
        assert_snapshots_eq!(
            block(&[], None, Add::default()).script(),
            snapbox::str![[r#"
...
  https://static.rust-lang.org/rustup/archive/1.29.0/x86_64-unknown-linux-gnu/rustup-init /rustup-init
...
SHELL ["/bin/sh", "-eux", "-c"]
ARG TARGETPLATFORM
RUN \
  --mount=from=xx,source=/usr/bin/xx-apk,dst=/usr/bin/xx-apk \
  --mount=from=xx,source=/usr/bin/xx-apt,dst=/usr/bin/xx-apt-get \
  --mount=from=xx,source=/usr/bin/xx-cc,dst=/usr/bin/xx-c++ \
  --mount=from=xx,source=/usr/bin/xx-cargo,dst=/usr/bin/xx-cargo \
  --mount=from=xx,source=/usr/bin/xx-cc,dst=/usr/bin/xx-cc \
  --mount=from=xx,source=/usr/bin/xx-cc,dst=/usr/bin/xx-clang \
  --mount=from=xx,source=/usr/bin/xx-cc,dst=/usr/bin/xx-clang++ \
  --mount=from=xx,source=/usr/bin/xx-go,dst=/usr/bin/xx-go \
  --mount=from=xx,source=/usr/bin/xx-info,dst=/usr/bin/xx-info \
  --mount=from=xx,source=/usr/bin/xx-ld-shas,dst=/usr/bin/xx-ld-shas \
  --mount=from=xx,source=/usr/bin/xx-verify,dst=/usr/bin/xx-verify \
  --mount=from=xx,source=/usr/bin/xx-windres,dst=/usr/bin/xx-windres \
  <<'EOR'
xx-apt-get update && DEBIAN_FRONTEND=noninteractive xx-apt-get satisfy --no-install-recommends -y ca-certificates gcc libc6-dev
EOR
ENV       CARGO_HOME=/usr/local/cargo \
         RUSTUP_HOME=/usr/local/rustup \
    RUSTUP_TOOLCHAIN=1.94.0-x86_64-unknown-linux-gnu \
               CARGO=/usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/bin/cargo \
               RUSTC=/usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/bin/rustc \
                PATH=/usr/local/cargo/bin:$PATH
RUN \
  --mount=from=rustup-1.94.0-x86_64-unknown-linux-gnu,source=/rustup-init,dst=/rustup-init \
  <<'EOR'
/rustup-init --verbose -y --no-modify-path --profile minimal --default-toolchain 1.94.0-x86_64-unknown-linux-gnu --default-host x86_64-unknown-linux-gnu
chmod -R a+w $RUSTUP_HOME $CARGO_HOME
EOR

"#]]
        );
    }

    #[test]
    fn components_and_a_cross_target() {
        let target = "armv7-unknown-linux-musleabihf";
        let block = block(&["clippy", "rustfmt"], Some(target), Add::default()).script();
        let patt = format!(
            " --default-host x86_64-unknown-linux-gnu --target {target} --component clippy,rustfmt\n"
        );
        assert!(block.contains(&patt), "no {patt} in {block}");
    }

    #[test]
    fn bases_that_differ_are_named_differently() {
        let host = block(&[], None, Add::default()).stage().clone();
        assert_eq!(&host, block(&[], None, Add::default()).stage());
        for other in [
            block(&[], Some("armv7-unknown-linux-musleabihf"), Add::default()),
            block(&["clippy"], None, Add::default()),
            block(&[], None, Add { apt: vec!["libssl-dev".into()], apk: vec![] }),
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
        assert_eq!(host_names[..2], ["rustup-1.94.0-x86_64-unknown-linux-gnu", "xx"]);
        assert_eq!(host.stages[..2], arm.stages[..2]);
        assert_ne!(host_names[2], arm_names[2]);
    }

    #[test]
    fn extra_packages_extend_the_baseline() {
        let add = || Add { apt: vec!["libssl-dev".into()], apk: vec!["openssl-dev".into()] };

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
            debs: None,
            rust: None,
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
mod same_ingredients_same_name {
    use test_case::test_case;

    use super::{Add, BaseImage};
    use crate::{green::Green, image_uri::ImageUri, rustup::Pinned};

    const ARM: &str = "aarch64-unknown-linux-gnu";

    /// The values these assert on change whenever the way bases get named does: be it the hash
    /// function, how `std` feeds it, or the text of every base.
    #[test_case(&[], None, &[], false => "rust-73ef3471d48c7e96"; "bare")]
    #[test_case(&["clippy"], None, &[], false => "rust-849a11ee9da5a0dc"; "a component")]
    #[test_case(&[], Some(ARM), &[], false => "rust-00f7d97b9749c105"; "a target")]
    #[test_case(&[], None, &["libssl-dev"], false => "rust-9b6a11d01f57bfcd"; "a package")]
    #[test_case(&[], None, &[], true => "rust-016eca21dc219509"; "bitrepro")]
    fn stage(components: &[&str], target: Option<&str>, apt: &[&str], bitrepro: bool) -> String {
        let owned = |xs: &[&str]| xs.iter().map(ToString::to_string).collect::<Vec<_>>();
        let toolchain = Some(Pinned::parse("1.99.0-x86_64-unknown-linux-gnu").unwrap());
        let image = ImageUri::std("debian:trixie-slim");
        let green = Green {
            base: BaseImage { image, toolchain, ..Default::default() },
            components: owned(components),
            add: Add { apt: owned(apt), apk: vec![] },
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
        let mut green =
            Green { base: BaseImage { toolchain, ..Default::default() }, ..Default::default() };
        green.base.rust = Some(green.make_rust_base(None)?);
        let read: Green = serde_json::from_str(&serde_json::to_string(&green)?)?;
        assert_eq!(read.base, green.base);
        assert!(read.base.toolchain.is_some() && read.base.rust.is_some());
        Ok(())
    }
}
