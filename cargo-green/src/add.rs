use serde::{Deserialize, Serialize};

use crate::{
    build::SOURCE_DATE_EPOCH,
    stage::{Script, Stage},
};

// TODO: pin major + lock by pulling
const XX: &str = "docker.io/tonistiigi/xx:1.6.1@sha256:923441d7c25f1e2eb5789f82d987693c47b8ed987c4ab3b075d6ed2b5d6779a3";

#[derive(Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "kebab-case")]
pub(crate) struct Add {
    #[doc = envdocs!(CARGOGREEN_ADD_APK)]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) apk: Vec<String>,

    #[doc = envdocs!(CARGOGREEN_ADD_APT)]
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
        let stage = Stage::new("xx").expect("PROOF: a valid name");
        let script = format!("FROM --platform=$BUILDPLATFORM {XX} AS {stage}");
        (!self.is_empty()).then_some(Script { stage, script })
    }

    // TODO: finer package installs per os/distro
    pub(crate) fn as_block(&self, last: &str, bitrepro: bool) -> String {
        if self.is_empty() {
            let block = format!("\n{last}\n", last = last.trim());
            return block;
        }

        // NOTE: `ARG TARGETPLATFORM` is needed by xx
        let block = format!(
            r#"
{last}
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
if command -v apk >/dev/null 2>&1; then
                                                      xx-apk     add     --no-cache                 {apk}
else
  xx-apt-get update && DEBIAN_FRONTEND=noninteractive xx-apt-get satisfy --no-install-recommends -y {apt}
{breadcrumbs}fi
{timestamp}EOR
"#,
            last = last.trim(),
            apk = quote_pkgs(&self.apk),
            apt = quote_pkgs(&self.apt),
            breadcrumbs = cleanup_apt_leftovers(bitrepro),
            timestamp = timestamp_what_run_changed(bitrepro),
        );

        // TODO: switch to colon-separated values because apt-satisfy may use commas
        //   cc https://askubuntu.com/a/1516406/719302 + find the whole grammar
        // > satisfy satisfies dependency strings, as used in Build-Depends.
        // > It also handles conflicts, by prefixing an argument with "Conflicts: ".

        // TODO: lock package resolving indexes to snaphots (date = base image's?)
        // https://github.com/reproducible-containers/repro-sources-list.sh/blob/39fbf150e3a5062d4c6b9a241f25af133e7cb6f0/repro-sources-list.sh
        // https://github.com/reproducible-containers/repro-get/blob/fcc0f1b7907fc0543d10b6934f1ef3a963bcd9c7/examples/gcc/Dockerfile
        block // TODO: install packages without network, using ADDs
    }
}

fn quote_pkgs(pkgs: &[String]) -> String {
    if pkgs.is_empty() {
        return "'<none>'".to_owned();
    }
    pkgs.iter().map(|pkg| quote_pkg(pkg)).collect::<Vec<_>>().join(" ")
}

fn quote_pkg(pkg: &str) -> String {
    String::from_utf8_lossy(&shell_quote::Sh::quote_vec(pkg)).into_owned()
}

#[test]
fn test_quote_pkgs() {
    assert_eq!(quote_pkgs(&[]), "'<none>'");
    assert_eq!(
        quote_pkgs(&["gcc".into(), "libssl-dev(>=3.5)".into(), "it's".into()]),
        r#"gcc libssl-dev'(>=3.5)' it\'s"#
    );
}

/// Package lists, caches and logs hold download times and such
fn cleanup_apt_leftovers(bitrepro: bool) -> &'static str {
    if bitrepro {
        "  rm -rf /var/lib/apt/lists/* /var/cache/apt/*.bin /var/cache/ldconfig/aux-cache /var/log/apt/* /var/log/*.log\n"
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
