//! A way to override the default "no network access" setting, per crate.
//!
//! NOTE the BuildKit runner makes "does RUN have net access?" part of its cache key,
//! ie. `RUN --network=none` and `RUN` don't share results.

use serde::{Deserialize, Serialize};

use crate::green::Green;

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
        matches!(network, Network::Default)
    }
}

impl Network {
    /// What follows `RUN`
    fn run_flag(self) -> &'static str {
        match self {
            Self::None => " --network=none",
            Self::Default => "",
        }
    }
}

impl Green {
    /// What follows the `RUN` calling `rustc` or the build script of this package.
    #[must_use]
    pub(crate) fn run_network_flag(&self, pkg_name: &str) -> &'static str {
        self.network(pkg_name, &self.cargo_env().pkg_version).run_flag()
    }

    /// Query what is granted.
    fn network(&self, name: &str, version: &str) -> Network {
        self.pkg_setting(name, version, |pkg| pkg.network).unwrap_or_default()
    }
}

#[cfg(test)]
mod who_gets_to_phone_home {
    use test_case::test_case;

    use super::Network;
    use crate::{
        green::{Computed, Green},
        pkg::{PkgVars, Pkgs},
        redact::Vars,
    };

    fn pkgs() -> Pkgs {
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

    fn green<const N: usize>(vars: [(&str, &str); N]) -> Green {
        let pkg_vars = PkgVars::from_env(&Vars::from(vars)).unwrap();
        Green {
            pkg: pkgs(),
            computed: Computed { pkg_vars, ..Default::default() },
            ..Default::default()
        }
    }

    #[test_case("openssl-sys", "0.9.1", Network::Default; "any version")]
    #[test_case("openssl", "0.9.1", Network::None; "another package")]
    #[test_case("zipsign-api", "0.1.5", Network::Default; "that version")]
    #[test_case("zipsign-api", "0.1.9", Network::None; "a newer one")]
    #[test_case("zipsign-api", "0.1.4", Network::None; "an older one")]
    #[test_case("zipsign-api", "0.2.0", Network::None; "an incompatible one")]
    #[test_case("something_else", "0.11.0", Network::Default; "within the range")]
    #[test_case("something_else", "0.42.0", Network::Default; "also within the range")]
    #[test_case("something_else", "0.10.0", Network::None; "below the range")]
    #[test_case("something_else", "1.0.0", Network::None; "above the range")]
    #[test_case("mixed", "1.0.0", Network::Default; "by name")]
    #[test_case("mixed", "2.0.0", Network::None; "denied by version")]
    #[test_case("mixed", "3.0.0", Network::Default; "at wins over requirement")]
    #[test_case("mixed", "3.1.0", Network::None; "the more precise at wins")]
    #[test_case("mixed", "4.0.0", Network::None; "requirement wins over name")]
    #[test_case("mixed", "4.1.0", Network::Default; "at within a requirement")]
    fn grants(name: &str, version: &str, network: Network) {
        assert_eq!(green([]).network(name, version), network);
    }

    #[test]
    fn every_setting_is_about_something() {
        let exprs: Vec<_> = pkgs().exprs().iter().map(ToString::to_string).collect();
        assert_eq!(
            exprs,
            [
                "mixed",
                "mixed@2.0.0",
                "mixed@3",
                "mixed@3.1",
                "mixed@4.1",
                "mixed:>=2, <4",
                "mixed:>=4, <6",
                "openssl-sys",
                "something_else:>=0.11, <1",
                "zipsign-api@0.1.5",
            ]
        );
    }

    #[test]
    fn nothing_by_default() {
        assert_eq!(Green::default().network("openssl-sys", "0.9.1"), Network::None);
    }

    #[test]
    fn variables_win_over_toml() {
        let green = green([
            ("CARGOGREEN_PKG_OPENSSL_NETWORK", "true"),
            ("CARGOGREEN_PKG_OPENSSL_SYS_NETWORK", "false"),
            ("CARGOGREEN_PKG_MIXED_3_NETWORK", "false"),
        ]);
        assert_eq!(green.network("openssl", "0.9.1"), Network::Default);
        assert_eq!(green.network("openssl-sys", "0.9.1"), Network::None);
        assert_eq!(green.network("zipsign-api", "0.1.5"), Network::Default);
        // Even over more precise TOML settings
        assert_eq!(green.network("mixed", "3.0.0"), Network::None);
        assert_eq!(green.network("mixed", "3.1.0"), Network::None);
        assert_eq!(green.network("mixed", "4.1.0"), Network::Default);
    }

    #[test_case("[a]"; "nothing set")]
    #[test_case("['a@^1']\nnetwork = true"; "bad version")]
    #[test_case("['a:nope']\nnetwork = true"; "bad requirement")]
    #[test_case("['a:^1.2']\nnetwork = true"; "another spelling")]
    #[test_case("['a:>=1']\nnetwork = true\n['a:>=2']\nnetwork = true"; "overlapping")]
    fn bad_toml(val: &str) {
        assert!(toml::from_str::<Pkgs>(val).is_err());
    }

    #[test]
    fn unknown_settings_are_only_unused() {
        let pkgs: Pkgs = toml::from_str(
            "[a]\nnetwork = true\nnope = 1\n[b.'1']\nnetwork = true\n['c@1']\nlater = true",
        )
        .unwrap();
        let unused: Vec<_> = pkgs.unused_keys().collect();
        assert_eq!(unused, ["pkg.a.nope", "pkg.b.1", "pkg.\"c@1\".later"]);
        assert_eq!(
            Green { pkg: pkgs, ..Default::default() }.network("a", "1.0.0"),
            Network::Default
        );
    }

    #[test]
    fn survives_the_trip_to_wrappers() {
        let json = serde_json::to_string(&pkgs()).unwrap();
        assert_eq!(serde_json::from_str::<Pkgs>(&json).unwrap(), pkgs());
    }
}
