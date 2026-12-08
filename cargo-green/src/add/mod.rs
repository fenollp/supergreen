use serde::{Deserialize, Serialize};

use self::apt::Debs;
use crate::{
    build::SOURCE_DATE_EPOCH,
    image_uri::ImageUri,
    stage::{Script, Stage},
};

pub(crate) mod apt;

// TODO: pin major + lock by pulling
const XX: &str = "docker.io/tonistiigi/xx:1.6.1@sha256:923441d7c25f1e2eb5789f82d987693c47b8ed987c4ab3b075d6ed2b5d6779a3";

#[derive(Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "kebab-case")]
pub(crate) struct Add {
    #[doc = envdocs2!(CARGOGREEN_ADD_APK)]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) apk: Vec<String>,

    #[doc = envdocs2!(CARGOGREEN_ADD_APT)]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) apt: Vec<String>,
}

impl Add {
    /// True when no OS packages are to be installed through apt/apk
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        let Self { apk, apt } = self;
        [apk, apt].iter().all(|x| x.is_empty())
    }

    /// Sums, sorts and dedupes multiple instances
    #[must_use]
    pub(crate) fn union(self, lhs: &Self) -> Self {
        let Self { mut apk, mut apt } = self;
        apk.extend(lhs.apk.iter().cloned());
        apt.extend(lhs.apt.iter().cloned());
        apk.sort();
        apt.sort();
        apk.dedup();
        apt.dedup();
        Self { apk, apt }
    }

    /// The stage [`Self::as_block`] installs packages with, if there are any to install
    #[must_use]
    pub(crate) fn xx(&self) -> Option<Script> {
        let stage = Stage::xx();
        let script = format!("FROM --platform=$BUILDPLATFORM {XX} AS {stage}");
        (!self.is_empty()).then_some(Script { stage, script })
    }

    /// The instructions installing packages atop `image`, if there are any to install
    ///
    /// TODO: finer package installs per os/distro (using crate-version-expressions)
    #[must_use]
    pub(crate) fn as_block(&self, image: &ImageUri, debs: Option<&Debs>, bitrepro: bool) -> String {
        let alpine = is_alpine(image);
        if let Some(debs) = debs.filter(|_| !alpine) {
            return debs.as_block(bitrepro);
        }

        // TODO: remove dep on xx? rustup-init
        // calling apt before ADDing toolchain should help share apt layer
        //   with also TODO: replace rustup usage with ADDs/RUNs at least in common case

        let pkgs = if alpine { &self.apk } else { &self.apt };
        if pkgs.is_empty() {
            return "".to_owned();
        }
        let pkgs = quote_pkgs(pkgs);

        // Output only the correct package manager command
        // (Helps support eg. yum without breaking cached apt builds)
        let install = if alpine {
            format!("xx-apk add --no-cache {pkgs}\n")
        } else {
            format!(
                "xx-apt-get update && DEBIAN_FRONTEND=noninteractive xx-apt-get satisfy --no-install-recommends -y {pkgs}\n{}",
                cleanup_apt_leftovers(bitrepro)
            )
        };
        // TODO? install packages using RUN --network=none, using ADDs and URLs to DEBs

        // NOTE: `ARG TARGETPLATFORM` is needed by xx
        let block = format!(
            r#"ARG TARGETPLATFORM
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
{install}{timestamp}EOR
"#,
            timestamp = timestamp_what_run_changed(bitrepro),
        );

        // TODO: switch to colon-separated values because apt-satisfy may use commas
        //   cc https://askubuntu.com/a/1516406/719302 + find the whole grammar
        // > satisfy satisfies dependency strings, as used in Build-Depends.
        // > It also handles conflicts, by prefixing an argument with "Conflicts: ".

        // TODO: lock package resolving indexes to snaphots (date = base image's?)
        // https://github.com/reproducible-containers/repro-sources-list.sh/blob/39fbf150e3a5062d4c6b9a241f25af133e7cb6f0/repro-sources-list.sh
        // https://github.com/reproducible-containers/repro-get/blob/fcc0f1b7907fc0543d10b6934f1ef3a963bcd9c7/examples/gcc/Dockerfile
        block
    }
}

pub(crate) fn quote_pkgs(pkgs: &[String]) -> String {
    pkgs.iter().map(|pkg| quote_pkg(pkg)).collect::<Vec<_>>().join(" ")
}

/// Whether the image installs packages with apk, rather than apt
///
/// TODO: do better once baseimage is overridable
#[must_use]
pub(crate) fn is_alpine(image: &ImageUri) -> bool {
    image.noscheme().contains("alpine")
}

fn quote_pkg(pkg: &str) -> String {
    String::from_utf8_lossy(&shell_quote::Sh::quote_vec(pkg)).into_owned()
}

#[test]
fn test_quote_pkgs() {
    assert_eq!(
        quote_pkgs(&["gcc".into(), "libssl-dev(>=3.5)".into(), "it's".into()]),
        r#"gcc libssl-dev'(>=3.5)' it\'s"#
    );
}

/// Package lists, caches and logs hold download times and such
pub(crate) fn cleanup_apt_leftovers(bitrepro: bool) -> &'static str {
    if bitrepro {
        "rm -rf /var/lib/apt/lists/* /var/cache/apt/*.bin /var/cache/ldconfig/aux-cache /var/log/apt/* /var/log/*.log\n"
    } else {
        ""
    }
}

pub(crate) fn retimestamp() -> String {
    format!("touch --no-dereference --date=@{SOURCE_DATE_EPOCH}")
}

/// With `bitrepro`, ends a RUN by timestamping what it created or changed with
/// `$SOURCE_DATE_EPOCH`: else its layer, as found in the build cache, holds the time it ran at.
/// Files kept as they were (e.g. installed with their package's timestamps) are left alone.
///
/// NOTE: the RUN must not create (nor remove) entries of `/`: that would bump its mtime past
/// whatever was written before.
#[must_use]
pub(crate) fn timestamp_what_run_changed(bitrepro: bool) -> String {
    if !bitrepro {
        return "".to_owned();
    }
    let touch = retimestamp();
    format!("find / -xdev -newer / -exec {touch} {{}} + 2>/dev/null || :\n")
}
