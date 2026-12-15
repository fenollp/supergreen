//! A way to override the default "no network access" setting, per crate.
//!
//! NOTE the BuildKit runner makes "does RUN have net access?" part of its cache key,
//! ie. `RUN --network=none` and `RUN` don't share results.

use std::mem;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{Dep, Deps, pkg_exprs};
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

impl Deps {
    /// Query what is granted.
    fn network(&self, name: &str, version: &str) -> Network {
        self.setting(name, version, |dep| dep.network).unwrap_or_default()
    }

    pub(crate) fn set_network(&mut self, val: &str, origin: &str) -> Result<()> {
        let exprs = pkg_exprs::parse_list(val, origin)?;
        let mut settings = mem::take(&mut self.0);
        settings.values_mut().for_each(|dep| dep.network = None);
        for expr in exprs {
            settings.entry(expr).or_default().network = Some(Network::Default);
        }
        settings.retain(|_, dep| *dep != Dep::default());
        *self = Self::checked(settings, origin)?;
        Ok(())
    }

    /// As [`Deps::set_network`] reads them. Grants only: what isn't granted isn't listed.
    #[must_use]
    pub(crate) fn network_list(&self) -> String {
        pkg_exprs::to_list(
            &self
                .0
                .iter()
                .filter_map(|(expr, dep)| (dep.network == Some(Network::Default)).then_some(expr))
                .cloned()
                .collect::<Vec<_>>(),
        )
    }
}

impl Green {
    /// What follows the `RUN` calling `rustc` or the build script of this package.
    #[must_use]
    pub(crate) fn run_network_flag(&self, pkg_name: &str) -> &'static str {
        self.deps.network(pkg_name, &self.cargo_env().pkg_version).run_flag()
    }
}

#[cfg(test)]
mod who_gets_to_phone_home {
    use anyhow::Result;
    use test_case::test_case;

    use super::{Deps, Network, pkg_exprs};

    fn from_env(val: &str) -> Result<Deps> {
        let mut deps = Deps::default();
        deps.set_network(val, "$VAR")?;
        Ok(deps)
    }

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
        let deps = from_env(val).unwrap();
        assert_eq!(deps.network("openssl-sys", "0.9.1"), Network::Default);
        assert_eq!(deps.network("zipsign-api", "0.1.5"), Network::Default);
        assert_eq!(deps.network("something_else", "0.11.2"), Network::Default);
        assert_eq!(deps.network("something_else", "0.10.0"), Network::None);
        assert_eq!(deps.network("mixed", "3.0.0"), Network::Default);
        assert_eq!(
            deps.network_list(),
            "mixed@3;openssl-sys;something_else:>=0.11, <1;zipsign-api@0.1.5"
        );
        assert_eq!(from_env(&deps.network_list()).unwrap(), deps);
    }

    #[test]
    fn env_replaces_what_toml_says() {
        let mut deps = deps();
        deps.set_network("openssl", "$VAR").unwrap();
        assert_eq!(deps.network("openssl", "0.9.1"), Network::Default);
        assert_eq!(deps.network("openssl-sys", "0.9.1"), Network::None);
        assert_eq!(deps.network_list(), "openssl");
    }

    #[test]
    fn overlapping_env_values() {
        let err = from_env("a:>=1.5;a:1.2").unwrap_err().to_string();
        assert_eq!(err, r#"$VAR has overlapping expressions: "a:1.2" and "a:>=1.5""#);
        from_env("a:>=1, <1.5;a:>=1.5;a@1.7;a;b:>=1").unwrap();
    }

    #[test]
    fn bad_env_values() {
        let err = from_env("a,b").unwrap_err().to_string();
        assert!(err.starts_with("$VAR "), "{err}");
    }

    #[test_case("[a]"; "nothing set")]
    #[test_case("['a@^1']\nnetwork = true"; "bad version")]
    #[test_case("['a:nope']\nnetwork = true"; "bad requirement")]
    #[test_case("['a:^1.2']\nnetwork = true"; "another spelling")]
    #[test_case("['a:>=1']\nnetwork = true\n['a:>=2']\nnetwork = true"; "overlapping")]
    fn bad_toml(val: &str) {
        assert!(toml::from_str::<Deps>(val).is_err());
    }

    #[test]
    fn unknown_settings_are_only_unused() {
        let deps: Deps = toml::from_str(
            "[a]\nnetwork = true\nnope = 1\n[b.'1']\nnetwork = true\n['c@1']\nlater = true",
        )
        .unwrap();
        let unused: Vec<_> = deps.unused_keys().collect();
        assert_eq!(unused, ["deps.a.nope", "deps.b.1", "deps.\"c@1\".later"]);
        assert_eq!(deps.network("a", "1.0.0"), Network::Default);
    }

    #[test]
    fn survives_the_trip_to_wrappers() {
        let json = serde_json::to_string(&deps()).unwrap();
        assert_eq!(serde_json::from_str::<Deps>(&json).unwrap(), deps());
    }
}
