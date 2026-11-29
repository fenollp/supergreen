//! Which network the `RUN`s calling `rustc` and build scripts get: none, but for the dependencies
//! granted it.
//!
//! This is set on each `RUN` and never with the runner's `--network` flag:
//! * BuildKit hashes the whole exec operation, network mode included, into a step's cache key.
//!   So `RUN --network=none` and `RUN` don't share results.
//! * `RUN --network=none` does share them with a plain `RUN` of a `--network=none` build.
//! * `RUN --network=default` can't undo a build-wide `--network=none`, so that flag is never set.
//!
//! The `RUN`s of base stages (installing the toolchain and OS packages) keep the default network.

use std::{collections::BTreeMap, fmt};

use anyhow::{Result, bail};
use semver::Version;
use serde::{Deserialize, Serialize};

use crate::pkg_exprs::{self, PkgExpr};

/// Ordered by how much is granted. Written in TOML as `network = true` or `false`.
#[derive(Debug, Copy, Clone, Default, Serialize, Deserialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(from = "bool", into = "bool")]
pub(crate) enum Network {
    #[default]
    None,
    Default,
}

impl From<bool> for Network {
    fn from(granted: bool) -> Self {
        if granted { Self::Default } else { Self::None }
    }
}

impl From<Network> for bool {
    fn from(network: Network) -> Self {
        network == Network::Default
    }
}

impl Network {
    /// What follows `RUN`
    #[must_use]
    pub(crate) fn run_flag(self) -> &'static str {
        match self {
            Self::None => " --network=none",
            Self::Default => "",
        }
    }
}

/// `[package.metadata.green.deps]`: settings of dependencies, by [`pkg_exprs`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "BTreeMap<PkgExpr, Dep>")]
pub(crate) struct Deps(BTreeMap<PkgExpr, Dep>);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Dep {
    network: Network,
}

impl TryFrom<BTreeMap<PkgExpr, Dep>> for Deps {
    type Error = anyhow::Error;

    fn try_from(settings: BTreeMap<PkgExpr, Dep>) -> Result<Self> {
        Self::checked(settings, "Dependency settings")
    }
}

impl Deps {
    /// Fails on requirements some version matches both: neither would win.
    fn checked(settings: BTreeMap<PkgExpr, Dep>, origin: &str) -> Result<Self> {
        let mut exprs = settings.keys();
        while let Some(a) = exprs.next() {
            if let Some(b) = exprs.clone().find(|b| a.overlaps(b)) {
                let (a, b) = (a.to_string(), b.to_string());
                bail!("{origin} has overlapping expressions: {a:?} and {b:?}")
            }
        }
        Ok(Self(settings))
    }

    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// What `name@version` is granted: by the most specific of the expressions about it.
    #[must_use]
    pub(crate) fn network(&self, name: &str, version: &str) -> Network {
        let version = Version::parse(version).ok();
        self.0
            .iter()
            .filter(|(expr, _)| match &version {
                Some(version) => expr.is_about(name, version),
                None => expr.name == name && expr.versions.is_none(),
            })
            .max_by_key(|(expr, _)| expr.specificity())
            .map(|(_, dep)| dep.network)
            .unwrap_or_default()
    }

    /// What each setting is about, granting or not.
    #[must_use]
    pub(crate) fn exprs(&self) -> Vec<PkgExpr> {
        self.0.keys().cloned().collect()
    }

    /// Grants what each of the [`pkg_exprs`] listed is about.
    pub(crate) fn parse(val: &str, origin: &str) -> Result<Self> {
        let exprs = pkg_exprs::parse_list(val, origin)?;
        let granted = exprs.into_iter().map(|expr| (expr, Dep { network: Network::Default }));
        Self::checked(granted.collect(), origin)
    }
}

/// As [`Deps::parse`] reads them. Grants only: what isn't granted isn't listed.
impl fmt::Display for Deps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let exprs: Vec<_> = self
            .0
            .iter()
            .filter(|(_, dep)| dep.network == Network::Default)
            .map(|(expr, _)| expr.clone())
            .collect();
        write!(f, "{}", pkg_exprs::to_list(&exprs))
    }
}

#[cfg(test)]
mod who_gets_to_phone_home {
    use test_case::test_case;

    use super::{Deps, Network};
    use crate::pkg_exprs;

    fn deps() -> Deps {
        toml::from_str(
            r#"
[openssl-sys]
network = true
['zipsign-api@0.1.5']
network = true
['something_else:>=0.11, <1']
network = true
[mixed]
network = true
['mixed@2.0.0']
network = false
['mixed@3']
network = true
['mixed@3.1']
network = false
['mixed:>=2, <4']
network = false
['mixed:>=4, <6']
network = false
['mixed@4.1']
network = true
"#,
        )
        .unwrap()
    }

    #[test_case("openssl-sys", "0.9.1", Network::Default; "any version")]
    #[test_case("openssl", "0.9.1", Network::None; "another package")]
    #[test_case("zipsign-api", "0.1.5", Network::Default; "that version")]
    #[test_case("zipsign-api", "0.1.9", Network::None; "a newer one")]
    #[test_case("zipsign-api", "0.1.4", Network::None; "an older one")]
    #[test_case("zipsign-api", "0.2.0", Network::None; "an incompatible one")]
    #[test_case("something_else", "0.11.0", Network::Default; "within the range")]
    #[test_case("something_else", "0.10.0", Network::None; "below the range")]
    #[test_case("something_else", "1.0.0", Network::None; "above the range")]
    #[test_case("mixed", "1.0.0", Network::Default; "by name")]
    #[test_case("mixed", "2.0.0", Network::None; "denied by version")]
    #[test_case("mixed", "3.0.0", Network::Default; "at wins over requirement")]
    #[test_case("mixed", "3.1.0", Network::None; "the more precise at wins")]
    #[test_case("mixed", "4.0.0", Network::None; "requirement wins over name")]
    #[test_case("mixed", "4.1.0", Network::Default; "at within a requirement")]
    fn grants(name: &str, version: &str, network: Network) {
        assert_eq!(deps().network(name, version), network);
    }

    #[test]
    fn every_setting_is_about_something() {
        assert_eq!(
            pkg_exprs::to_list(&deps().exprs()),
            "mixed;mixed@2.0.0;mixed@3;mixed@3.1;mixed@4.1;mixed:>=2, <4;mixed:>=4, <6;openssl-sys;\
             something_else:>=0.11, <1;zipsign-api@0.1.5"
        );
    }

    #[test]
    fn nothing_by_default() {
        assert_eq!(Deps::default().network("openssl-sys", "0.9.1"), Network::None);
    }

    #[test]
    fn env_values() {
        let val = "openssl-sys;zipsign-api@0.1.5;something_else:>=0.11, <1;mixed@3";
        let deps = Deps::parse(val, "$VAR").unwrap();
        assert_eq!(deps.network("openssl-sys", "0.9.1"), Network::Default);
        assert_eq!(deps.network("zipsign-api", "0.1.5"), Network::Default);
        assert_eq!(deps.network("something_else", "0.11.2"), Network::Default);
        assert_eq!(deps.network("something_else", "0.10.0"), Network::None);
        assert_eq!(deps.network("mixed", "3.0.0"), Network::Default);
        assert_eq!(
            deps.to_string(),
            "mixed@3;openssl-sys;something_else:>=0.11, <1;zipsign-api@0.1.5"
        );
        assert_eq!(Deps::parse(&deps.to_string(), "$VAR").unwrap(), deps);
    }

    #[test]
    fn overlapping_env_values() {
        let err = Deps::parse("a:>=1.5;a:1.2", "$VAR").unwrap_err().to_string();
        assert_eq!(err, r#"$VAR has overlapping expressions: "a:1.2" and "a:>=1.5""#);
        Deps::parse("a:>=1, <1.5;a:>=1.5;a@1.7;a;b:>=1", "$VAR").unwrap();
    }

    #[test]
    fn bad_env_values() {
        let err = Deps::parse("a,b", "$VAR").unwrap_err().to_string();
        assert!(err.starts_with("$VAR "), "{err}");
    }

    #[test_case("[a]"; "nothing set")]
    #[test_case("[a]\nnetwork = true\nnope = 1"; "unknown setting")]
    #[test_case("[a.'1']\nnetwork = true"; "requirement as a subtable")]
    #[test_case("['a@^1']\nnetwork = true"; "bad version")]
    #[test_case("['a:nope']\nnetwork = true"; "bad requirement")]
    #[test_case("['a:^1.2']\nnetwork = true"; "another spelling")]
    #[test_case("['a:>=1']\nnetwork = true\n['a:>=2']\nnetwork = true"; "overlapping")]
    fn bad_toml(val: &str) {
        assert!(toml::from_str::<Deps>(val).is_err());
    }

    #[test]
    fn survives_the_trip_to_wrappers() {
        let json = serde_json::to_string(&deps()).unwrap();
        assert_eq!(serde_json::from_str::<Deps>(&json).unwrap(), deps());
    }
}
