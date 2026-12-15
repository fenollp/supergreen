//! `$CARGOGREEN_PKG_*` variables: [`Pkg`] settings, one per variable, each about a package
//! (and maybe some of its versions). Names are as cargo names its variables: the package's name
//! uppercased and having `-` translated to `_`, then maybe a partial version, `.` translated to `_`,
//! then the setting's name, the same way.
//!
//! As with cargo, names get computed from what they are about, never parsed:
//! `$CARGOGREEN_PKG_X86_64_NETWORK` is about any `x86_64` as well as about `x86@64`.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, anyhow, bail};
use semver::Version as SemVer;
use serde::{Deserialize, Serialize};

use super::{Pkg, pkg_exprs::is_pkg_name};
use crate::{all_our_envs::CARGOGREEN_PKG_, redact::Vars};

/// A setting as variables: what ends their names, and how their values read and write.
struct Setting {
    suffix: &'static str,
    set: fn(&mut Pkg, &str) -> Result<()>,
    get: fn(&Pkg) -> Option<String>,
}

const SETTINGS: &[Setting] = &[
    Setting {
        suffix: "_NETWORK",
        set: |pkg, val| {
            pkg.network = Some(boolean(val)?.into());
            Ok(())
        },
        get: |pkg| pkg.network.map(|network| bool::from(network).to_string()),
    },
    Setting {
        suffix: "_WRITABLE",
        set: |pkg, val| {
            pkg.writable = Some(boolean(val)?);
            Ok(())
        },
        get: |pkg| pkg.writable.map(|writable| writable.to_string()),
    },
];

/// As cargo reads them from variables
fn boolean(val: &str) -> Result<bool> {
    match val {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => bail!("must be true or false, not {val:?}"),
    }
}

/// Settings of `$CARGOGREEN_PKG_*` variables, keyed by what names the package in them.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct PkgVars(BTreeMap<String, Pkg>);

impl PkgVars {
    pub(crate) fn from_env(env: &Vars) -> Result<Self> {
        let mut settings: BTreeMap<String, Pkg> = BTreeMap::new();
        for (var, val) in env {
            let Some(rest) = var.strip_prefix(CARGOGREEN_PKG_!()) else { continue };
            // The longest, should one suffix end another
            let Some(Setting { suffix, set, .. }) = SETTINGS
                .iter()
                .filter(|setting| rest.ends_with(setting.suffix))
                .max_by_key(|setting| setting.suffix.len())
            else {
                let suffixes: Vec<_> = SETTINGS.iter().map(|setting| setting.suffix).collect();
                bail!("${var} names no setting: it ends with none of {}", suffixes.join(", "))
            };
            let key = &rest[..rest.len() - suffix.len()];
            if !key.is_ascii() {
                bail!("${var} is not ASCII: neither shells nor Rust take such names")
            }
            if !is_pkg_name(key) {
                bail!("${var} does not name a package")
            }
            let spelled = spelling(key);
            if spelled != key {
                bail!("${var} is to be written {CARGOGREEN_PKG_}{spelled}{suffix}")
            }
            set(settings.entry(key.to_owned()).or_default(), val)
                .map_err(|e| anyhow!("${var} {e}"))?;
        }
        Ok(Self(settings))
    }

    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// What `get` finds for `name@version`, in the most specific variable about it having some.
    pub(super) fn setting<T>(
        &self,
        name: &str,
        version: &str,
        get: impl Fn(&Pkg) -> Option<T>,
    ) -> Option<T> {
        keys(name, version).iter().rev().find_map(|key| get(self.0.get(key)?))
    }

    /// The variables that are about none of these packages.
    pub(super) fn unmatched(&self, packages: &BTreeSet<(String, SemVer)>) -> Vec<String> {
        let known: BTreeSet<_> =
            packages.iter().flat_map(|(name, version)| keys(name, &version.to_string())).collect();
        self.each().filter(|(key, ..)| !known.contains(*key)).map(|(_, var, _)| var).collect()
    }

    /// Each variable's name and value, as [`PkgVars::from_env`] reads them.
    pub(crate) fn vars(&self) -> impl Iterator<Item = (String, String)> {
        self.each().map(|(_, var, val)| (var, val))
    }

    /// Each variable's key, name and value
    fn each(&self) -> impl Iterator<Item = (&String, String, String)> {
        self.0.iter().flat_map(|(key, pkg)| {
            SETTINGS.iter().filter_map(move |Setting { suffix, get, .. }| {
                Some((key, format!("{}{key}{suffix}", CARGOGREEN_PKG_!()), get(pkg)?))
            })
        })
    }
}

/// As in a variable name
fn spelling(name: &str) -> String {
    name.to_uppercase().replace('-', "_")
}

/// The names of packages in variables about `name@version`, from the least specific to the most.
///
/// Only names the package, unless `version` is a release: versions in names have no pre-release.
fn keys(name: &str, version: &str) -> Vec<String> {
    let name = spelling(name);
    let release = SemVer::parse(version).ok().filter(|version| version.pre.is_empty());
    let versions = release.map(|SemVer { major, minor, patch, .. }| {
        [format!("{major}"), format!("{major}_{minor}"), format!("{major}_{minor}_{patch}")]
    });
    let versioned = versions.into_iter().flatten().map(|version| format!("{name}_{version}"));
    [name.clone()].into_iter().chain(versioned).collect()
}

#[cfg(test)]
mod named_as_cargo_would {
    use std::collections::BTreeSet;

    use anyhow::Result;
    use semver::Version as SemVer;
    use test_case::test_case;

    use super::{PkgVars, keys};
    use crate::{pkg::network::Network, redact::Vars};

    fn from_env<const N: usize>(vars: [(&str, &str); N]) -> Result<PkgVars> {
        PkgVars::from_env(&Vars::from(vars))
    }

    fn network(vars: &PkgVars, name: &str, version: &str) -> Option<Network> {
        vars.setting(name, version, |pkg| pkg.network)
    }

    #[test_case("openssl-sys", "0.9.1", &["OPENSSL_SYS", "OPENSSL_SYS_0", "OPENSSL_SYS_0_9", "OPENSSL_SYS_0_9_1"]; "release")]
    #[test_case("a", "1.0.0-alpha", &["A"]; "pre release")]
    #[test_case("a", "1.0.0+build", &["A", "A_1", "A_1_0", "A_1_0_0"]; "build metadata")]
    #[test_case("a", "nope", &["A"]; "no version")]
    fn names(name: &str, version: &str, expected: &[&str]) {
        assert_eq!(keys(name, version), expected);
    }

    #[test]
    fn as_in_the_readme() {
        let vars = from_env([
            ("CARGOGREEN_PKG_OPENSSL_SYS_NETWORK", "true"),
            ("CARGOGREEN_PKG_ZIPSIGN_API_0_1_5_NETWORK", "true"),
            ("CARGOGREEN_PKG_SOMETHING_ELSE_0_11_NETWORK", "true"),
            ("CARGOGREEN_PKG_SOMETHING_ELSE_1_NETWORK", "false"),
            ("CARGOGREEN_RUNNER", "none"),
        ])
        .unwrap();
        assert_eq!(network(&vars, "openssl-sys", "0.9.1"), Some(Network::Default));
        assert_eq!(network(&vars, "openssl_sys", "0.9.1"), Some(Network::Default));
        assert_eq!(network(&vars, "openssl", "0.9.1"), None);
        assert_eq!(network(&vars, "zipsign-api", "0.1.5"), Some(Network::Default));
        assert_eq!(network(&vars, "zipsign-api", "0.1.6"), None);
        assert_eq!(network(&vars, "something_else", "0.11.2"), Some(Network::Default));
        assert_eq!(network(&vars, "something_else", "0.12.0"), None);
        assert_eq!(network(&vars, "something_else", "1.4.0"), Some(Network::None));
        assert_eq!(network(&vars, "something_else", "1.0.0-rc.1"), None);
        assert_eq!(
            vars.vars().collect::<Vec<_>>(),
            [
                ("CARGOGREEN_PKG_OPENSSL_SYS_NETWORK", "true"),
                ("CARGOGREEN_PKG_SOMETHING_ELSE_0_11_NETWORK", "true"),
                ("CARGOGREEN_PKG_SOMETHING_ELSE_1_NETWORK", "false"),
                ("CARGOGREEN_PKG_ZIPSIGN_API_0_1_5_NETWORK", "true"),
            ]
            .map(|(var, val)| (var.to_owned(), val.to_owned()))
        );
    }

    #[test]
    fn the_most_precise_wins() {
        let vars = from_env([
            ("CARGOGREEN_PKG_A_NETWORK", "true"),
            ("CARGOGREEN_PKG_A_1_NETWORK", "false"),
            ("CARGOGREEN_PKG_A_1_4_NETWORK", "true"),
            ("CARGOGREEN_PKG_A_1_4_3_NETWORK", "false"),
        ])
        .unwrap();
        assert_eq!(network(&vars, "a", "2.0.0"), Some(Network::Default));
        assert_eq!(network(&vars, "a", "1.0.0"), Some(Network::None));
        assert_eq!(network(&vars, "a", "1.4.0"), Some(Network::Default));
        assert_eq!(network(&vars, "a", "1.4.3"), Some(Network::None));
        assert_eq!(network(&vars, "a", "1.4.3-rc.1"), Some(Network::Default));
    }

    #[test]
    fn ambiguous_names_are_about_both() {
        let vars = from_env([("CARGOGREEN_PKG_X86_64_NETWORK", "true")]).unwrap();
        assert_eq!(network(&vars, "x86_64", "0.15.2"), Some(Network::Default));
        assert_eq!(network(&vars, "x86", "64.0.0"), Some(Network::Default));
        assert_eq!(network(&vars, "x86", "0.47.0"), None);
    }

    #[test]
    fn all_that_match_nothing() {
        let vars = from_env([
            ("CARGOGREEN_PKG_A_NETWORK", "true"),
            ("CARGOGREEN_PKG_A_1_NETWORK", "true"),
            ("CARGOGREEN_PKG_A_2_0_0_NETWORK", "true"),
            ("CARGOGREEN_PKG_A_3_NETWORK", "true"),
            ("CARGOGREEN_PKG_B_0_1_NETWORK", "true"),
            ("CARGOGREEN_PKG_B_0_2_NETWORK", "true"),
            ("CARGOGREEN_PKG_C_NETWORK", "true"),
            ("CARGOGREEN_PKG_C_1_NETWORK", "true"),
        ])
        .unwrap();
        let packages = BTreeSet::from(
            [("a", "1.2.0"), ("a", "2.0.0"), ("b", "0.1.0")]
                .map(|(name, version)| (name.to_owned(), SemVer::parse(version).unwrap())),
        );
        assert_eq!(
            vars.unmatched(&packages),
            [
                "CARGOGREEN_PKG_A_3_NETWORK",
                "CARGOGREEN_PKG_B_0_2_NETWORK",
                "CARGOGREEN_PKG_C_NETWORK",
                "CARGOGREEN_PKG_C_1_NETWORK"
            ]
        );
    }

    #[test_case("CARGOGREEN_PKG_NETWORK", "$CARGOGREEN_PKG_NETWORK names no setting: it ends with none of _NETWORK, _WRITABLE"; "no name")]
    #[test_case("CARGOGREEN_PKG_A", "$CARGOGREEN_PKG_A names no setting: it ends with none of _NETWORK, _WRITABLE"; "no setting")]
    #[test_case("CARGOGREEN_PKG_A_NETWROK", "$CARGOGREEN_PKG_A_NETWROK names no setting: it ends with none of _NETWORK, _WRITABLE"; "misspelled setting")]
    #[test_case("CARGOGREEN_PKG_A_network", "$CARGOGREEN_PKG_A_network names no setting: it ends with none of _NETWORK, _WRITABLE"; "lowercase setting")]
    #[test_case("CARGOGREEN_PKG__NETWORK", "$CARGOGREEN_PKG__NETWORK does not name a package"; "empty name")]
    #[test_case("CARGOGREEN_PKG_1A_NETWORK", "$CARGOGREEN_PKG_1A_NETWORK does not name a package"; "digit first")]
    #[test_case("CARGOGREEN_PKG_CAFÉ_NETWORK", "$CARGOGREEN_PKG_CAFÉ_NETWORK is not ASCII: neither shells nor Rust take such names"; "accented")]
    #[test_case("CARGOGREEN_PKG_A.1_NETWORK", "$CARGOGREEN_PKG_A.1_NETWORK does not name a package"; "dotted")]
    #[test_case("CARGOGREEN_PKG_openssl-sys_NETWORK", "$CARGOGREEN_PKG_openssl-sys_NETWORK is to be written $CARGOGREEN_PKG_OPENSSL_SYS_NETWORK"; "as a crate name")]
    fn bad_names(var: &str, err: &str) {
        assert_eq!(from_env([(var, "true")]).unwrap_err().to_string(), err);
    }

    #[test_case(""; "empty")]
    #[test_case("1"; "a number")]
    #[test_case("True"; "capitalized")]
    #[test_case("{ network = true }"; "a table")]
    fn bad_values(val: &str) {
        let err = from_env([("CARGOGREEN_PKG_A_NETWORK", val)]).unwrap_err().to_string();
        assert_eq!(err, format!("$CARGOGREEN_PKG_A_NETWORK must be true or false, not {val:?}"));
    }

    #[test]
    fn survives_the_trip_to_wrappers() {
        let vars = from_env([("CARGOGREEN_PKG_A_1_NETWORK", "true")]).unwrap();
        let json = serde_json::to_string(&vars).unwrap();
        assert_eq!(serde_json::from_str::<PkgVars>(&json).unwrap(), vars);
    }
}
