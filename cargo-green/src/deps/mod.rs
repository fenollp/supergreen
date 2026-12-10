//! Settings `[package.metadata.green.deps]`: per-dependency.
//!
//! Crates versions expressions are defined in [`pkg_exprs`].

use std::{
    collections::{BTreeMap, BTreeSet},
    mem,
};

use anyhow::{Result, bail};
use network::Network;
use pkg_exprs::PkgExpr;
use semver::Version as SemVer;
use serde::{Deserialize, Serialize};

use crate::{
    all_our_envs::{CARGOGREEN_DEPS_NETWORK, CARGOGREEN_DEPS_WRITABLE_SOURCES},
    green::{Green, toml_name},
};

mod network;
mod pkg_exprs;
mod writable_sources;

/// Crate-specific configuration settings
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct Dep {
    #[doc = envdocs2!(CARGOGREEN_DEPS_NETWORK)]
    #[serde(skip_serializing_if = "Option::is_none")]
    network: Option<Network>,

    #[doc = envdocs2!(CARGOGREEN_DEPS_WRITABLE_SOURCES)]
    #[serde(skip_serializing_if = "Option::is_none")]
    writable_sources: Option<bool>,
}

/// Maps an expression to package-specific configuration settings
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "BTreeMap<PkgExpr, Dep>")]
pub(crate) struct Deps(BTreeMap<PkgExpr, Dep>);

impl TryFrom<BTreeMap<PkgExpr, Dep>> for Deps {
    type Error = anyhow::Error;

    fn try_from(settings: BTreeMap<PkgExpr, Dep>) -> Result<Self> {
        Self::checked(settings, &toml_name("deps"))
    }
}

impl Deps {
    fn checked(settings: BTreeMap<PkgExpr, Dep>, origin: &str) -> Result<Self> {
        if let Some((expr, _)) = settings.iter().find(|(_, dep)| **dep == Dep::default()) {
            bail!("{origin} sets nothing for {:?}", expr.to_string())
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

    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// What `get` finds for `name@version`, in the most specific setting about it having some.
    fn setting<T>(&self, name: &str, version: &str, get: impl Fn(&Dep) -> Option<T>) -> Option<T> {
        let version = SemVer::parse(version).ok();
        self.0
            .iter()
            .filter(|(expr, _)| match &version {
                Some(version) => expr.is_about(name, version),
                None => expr.name == name && expr.expr.is_none(),
            })
            .filter_map(|(expr, dep)| Some((expr.specificity(), get(dep)?)))
            .max_by_key(|(specificity, _)| *specificity)
            .map(|(_, value)| value)
    }

    fn exprs(&self) -> Vec<PkgExpr> {
        self.0.keys().cloned().collect()
    }

    /// Replaces what `field` grants with grants to the expressions of `val` (a list).
    fn set_grants<T>(
        &mut self,
        val: &str,
        origin: &str,
        field: fn(&mut Dep) -> &mut Option<T>,
        granted: T,
    ) -> Result<()>
    where
        T: Copy,
    {
        let exprs = pkg_exprs::parse_list(val, origin)?;
        let mut settings = mem::take(&mut self.0);
        settings.values_mut().for_each(|dep| *field(dep) = None);
        for expr in exprs {
            *field(settings.entry(expr).or_default()) = Some(granted);
        }
        settings.retain(|_, dep| *dep != Dep::default());
        *self = Self::checked(settings, origin)?;
        Ok(())
    }

    /// As [`Deps::set_grants`] reads them. Grants only: what isn't granted isn't listed.
    fn grants_list(&self, granted: impl Fn(&Dep) -> bool) -> String {
        pkg_exprs::to_list(
            &self
                .0
                .iter()
                .filter(|(_, dep)| granted(dep))
                .map(|(expr, _)| expr.clone())
                .collect::<Vec<_>>(),
        )
    }
}

impl Green {
    /// Fails on [`pkg_exprs`] about none of these `Cargo.lock` packages, listing them all.
    pub(crate) fn check_pkg_exprs(&self, packages: &BTreeSet<(String, SemVer)>) -> Result<()> {
        let unmatched = pkg_exprs::unmatched(self.deps.exprs(), packages);
        if unmatched.is_empty() {
            return Ok(());
        }
        let vars: Vec<_> = [CARGOGREEN_DEPS_NETWORK, CARGOGREEN_DEPS_WRITABLE_SOURCES]
            .into_iter()
            .filter(|var| self.env(&var[1..]).is_some())
            .collect();
        let origin = if vars.is_empty() { toml_name("deps") } else { vars.join(", ") };
        let unmatched: String = unmatched.iter().map(|expr| format!("\n  {expr}")).collect();
        bail!(
            "{origin} has expressions matching no package of Cargo.lock (is it up to date?):{unmatched}"
        )
    }
}

#[cfg(test)]
mod who_matches_nothing {
    use std::collections::BTreeSet;

    use cargo_toml::Manifest;
    use semver::Version as SemVer;
    use test_case::test_case;

    use crate::{green::Green, redact::Vars};

    #[test_case(None, "[metadata.green.deps]", "from-toml")]
    #[test_case(Some("from-env"), "$CARGOGREEN_DEPS_NETWORK", "from-env")]
    fn is_told_wherever_it_was_set(var: Option<&str>, origin: &str, expr: &str) {
        let manifest = Manifest::from_str(
            r#"
[package]
name = "test-package"

[package.metadata.green.deps.from-toml]
network = true
"#,
        )
        .unwrap();
        let env: Vars = var
            .map(|val| ("CARGOGREEN_DEPS_NETWORK".to_owned(), val.to_owned()))
            .into_iter()
            .collect();
        let green = Green::new_from_env_then_manifest(env, &manifest).unwrap();

        let packages = BTreeSet::from([("itoa".to_owned(), SemVer::new(1, 0, 0))]);
        let err = green.check_pkg_exprs(&packages).unwrap_err().to_string();
        assert_eq!(
            err,
            format!(
                "{origin} has expressions matching no package of Cargo.lock (is it up to date?):\n  \
                 {expr}"
            )
        );
    }
}
