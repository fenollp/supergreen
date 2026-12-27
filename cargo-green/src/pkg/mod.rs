//! Settings `[package.metadata.green.pkg]`: per-package, as cargo's profile overrides
//! (`[profile.dev.package.foo]`). Then `$CARGOGREEN_PKG_*` variables, which win over these.
//!
//! Crates versions expressions are defined in [`pkg_exprs`], variable names in [`vars`].

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use network::Network;
use pkg_exprs::PkgExpr;
use semver::Version as SemVer;
use serde::{Deserialize, Serialize};

use crate::{
    all_our_envs::CARGOGREEN_PKG_,
    green::{Green, toml_name},
    unused::{Unused, toml_key},
};

mod network;
mod pkg_exprs;
mod vars;
mod writable;

pub(crate) use vars::PkgVars;

/// Package-specific configuration settings: each is optional, so more precise ones win.
#[doc = envdocs2!(CARGOGREEN_PKG_, "expr")]
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
struct Pkg {
    /// Whether compiling the package and running its build script get network access
    #[serde(skip_serializing_if = "Option::is_none")]
    network: Option<Network>,

    /// Whether the package gets to write into its own sources, as `cargo` lets it
    #[serde(skip_serializing_if = "Option::is_none")]
    writable: Option<bool>,

    #[serde(flatten, skip_serializing)]
    unused: Unused,
}

/// Maps an expression to package-specific configuration settings
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "BTreeMap<PkgExpr, Pkg>")]
pub(crate) struct Pkgs(BTreeMap<PkgExpr, Pkg>);

impl TryFrom<BTreeMap<PkgExpr, Pkg>> for Pkgs {
    type Error = anyhow::Error;

    fn try_from(settings: BTreeMap<PkgExpr, Pkg>) -> Result<Self> {
        let origin = toml_name("pkg");
        for (expr, pkg) in &settings {
            if *pkg == Pkg::default() {
                bail!("{origin} sets nothing for {:?}", expr.to_string())
            }
        }
        let mut exprs = settings.keys();
        while let Some(a) = exprs.next() {
            if let Some(b) = exprs.clone().find(|b| a.overlaps(b)) {
                let (a, b) = (a.to_string(), b.to_string());
                bail!("{origin} has overlapping expressions: {a:?} and {b:?}")
            }
        }
        Ok(Self(settings))
    }
}

impl Pkgs {
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// What `get` finds for `name@version`, in the most specific setting about it having some.
    fn setting<T>(&self, name: &str, version: &str, get: impl Fn(&Pkg) -> Option<T>) -> Option<T> {
        let version = SemVer::parse(version).ok();
        self.0
            .iter()
            .filter(|(expr, _)| match &version {
                Some(version) => expr.is_about(name, version),
                None => expr.name == name && expr.expr.is_none(),
            })
            .filter_map(|(expr, pkg)| Some((expr.specificity(), get(pkg)?)))
            .max_by_key(|(specificity, _)| *specificity)
            .map(|(_, value)| value)
    }

    fn exprs(&self) -> Vec<PkgExpr> {
        self.0.keys().cloned().collect()
    }

    /// Keys of settings we don't know of, as dotted TOML keys.
    pub(crate) fn unused_keys(&self) -> impl Iterator<Item = String> {
        self.0.iter().flat_map(|(expr, pkg)| {
            pkg.unused.keys(&format!("pkg.{}.", toml_key(&expr.to_string()))).collect::<Vec<_>>()
        })
    }
}

impl Green {
    /// Whether some package-specific settings are set, through TOML or variables.
    #[must_use]
    pub(crate) fn has_pkg_settings(&self) -> bool {
        !self.pkg.is_empty() || !self.computed.pkg_vars.is_empty()
    }

    /// What `get` finds for this package: variables win over TOML, setting by setting.
    fn pkg_setting<T>(
        &self,
        name: &str,
        version: &str,
        get: impl Fn(&Pkg) -> Option<T>,
    ) -> Option<T> {
        (self.computed.pkg_vars.setting(name, version, &get))
            .or_else(|| self.pkg.setting(name, version, get))
    }

    /// Fails on settings about none of these `Cargo.lock` packages, listing them all.
    pub(crate) fn check_pkg_exprs(&self, packages: &BTreeSet<(String, SemVer)>) -> Result<()> {
        let unmatched = self.computed.pkg_vars.unmatched(packages);
        if !unmatched.is_empty() {
            let unmatched: String = unmatched.iter().map(|var| format!("\n  ${var}")).collect();
            bail!(
                "Some {CARGOGREEN_PKG_}* match no package of Cargo.lock (is it up to date?):{unmatched}"
            )
        }
        let unmatched = pkg_exprs::unmatched(self.pkg.exprs(), packages);
        if !unmatched.is_empty() {
            let unmatched: String = unmatched.iter().map(|expr| format!("\n  {expr}")).collect();
            bail!(
                "{} has expressions matching no package of Cargo.lock (is it up to date?):{unmatched}",
                toml_name("pkg")
            )
        }
        Ok(())
    }
}

#[cfg(test)]
mod who_matches_nothing {
    use std::collections::BTreeSet;

    use cargo_toml::Manifest;
    use semver::Version as SemVer;
    use test_case::test_case;

    use crate::{green::Green, redact::Vars};

    fn green(var: Option<&str>) -> Green {
        let manifest = Manifest::from_str(
            r#"
[package]
name = "test-package"

[package.metadata.green.pkg.from-toml]
network = true
"#,
        )
        .unwrap();
        let env: Vars = var.map(|var| (var.to_owned(), "true".to_owned())).into_iter().collect();
        Green::new_from_env_then_manifests(env, &manifest, None).unwrap()
    }

    #[test_case(None, "[metadata.green.pkg] has expressions matching no package of Cargo.lock (is it up to date?):\n  from-toml"; "toml")]
    #[test_case(Some("CARGOGREEN_PKG_FROM_ENV_1_NETWORK"), "Some $CARGOGREEN_PKG_* match no package of Cargo.lock (is it up to date?):\n  $CARGOGREEN_PKG_FROM_ENV_1_NETWORK"; "env first")]
    fn is_told_wherever_it_was_set(var: Option<&str>, err: &str) {
        let packages = BTreeSet::from([("itoa".to_owned(), SemVer::new(1, 0, 0))]);
        assert_eq!(green(var).check_pkg_exprs(&packages).unwrap_err().to_string(), err);
    }

    #[test]
    fn both_match() {
        let packages = BTreeSet::from(
            [("from-toml", "1.0.0"), ("from-env", "1.2.3")]
                .map(|(name, version)| (name.to_owned(), SemVer::parse(version).unwrap())),
        );
        green(Some("CARGOGREEN_PKG_FROM_ENV_1_NETWORK")).check_pkg_exprs(&packages).unwrap();
    }
}
