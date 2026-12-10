//! A way to let a crate write into its own sources, per crate.
//!
//! Sources get mounted read-only, for compiling a crate and for running its build script.
//! Some build scripts write next to their code (eg. `npm install` putting `node_modules`
//! in a crate's `webui/`). A grant mounts that crate's sources with `rw`: what gets written
//! is then thrown away once the `RUN` is done, never reaching the host's sources.

use anyhow::Result;

use super::Deps;
use crate::green::Green;

impl Deps {
    /// Query what is granted.
    fn writable_sources(&self, name: &str, version: &str) -> bool {
        self.setting(name, version, |dep| dep.writable_sources).unwrap_or_default()
    }

    pub(crate) fn set_writable_sources(&mut self, val: &str, origin: &str) -> Result<()> {
        self.set_grants(val, origin, |dep| &mut dep.writable_sources, true)
    }

    /// As [`Deps::set_writable_sources`] reads them. Grants only: what isn't granted isn't listed.
    #[must_use]
    pub(crate) fn writable_sources_list(&self) -> String {
        self.grants_list(|dep| dep.writable_sources == Some(true))
    }
}

impl Green {
    /// What follows the source mounts of the `RUN` calling `rustc` or the build script of this package.
    #[must_use]
    pub(crate) fn sources_mount_flag(&self, pkg_name: &str) -> &'static str {
        if self.deps.writable_sources(pkg_name, &self.cargo_env().pkg_version) { ",rw" } else { "" }
    }
}

#[cfg(test)]
mod who_gets_to_scribble {
    use anyhow::Result;

    use super::Deps;

    fn from_env(val: &str) -> Result<Deps> {
        let mut deps = Deps::default();
        deps.set_writable_sources(val, "$VAR")?;
        Ok(deps)
    }

    #[test]
    fn nothing_by_default() {
        assert!(!Deps::default().writable_sources("librqbit", "9.1.0"));
    }

    #[test]
    fn from_toml() {
        let deps: Deps = toml::from_str(
            r#"
[librqbit]
writable-sources = true
['librqbit@9.0']
writable-sources = false
[openssl-sys]
network = true
"#,
        )
        .unwrap();
        assert!(deps.writable_sources("librqbit", "9.1.0"));
        assert!(!deps.writable_sources("librqbit", "9.0.2"));
        assert!(!deps.writable_sources("openssl-sys", "0.9.1"));
        assert_eq!(deps.writable_sources_list(), "librqbit");
        assert_eq!(deps.network_list(), "openssl-sys");
    }

    #[test]
    fn env_values() {
        let deps = from_env("librqbit;songrec@0.8.4").unwrap();
        assert!(deps.writable_sources("librqbit", "9.1.0"));
        assert!(deps.writable_sources("songrec", "0.8.4"));
        assert!(!deps.writable_sources("songrec", "0.8.5"));
        assert_eq!(from_env(&deps.writable_sources_list()).unwrap(), deps);
    }

    #[test]
    fn env_keeps_other_settings() {
        let mut deps: Deps =
            toml::from_str("[a]\nnetwork = true\nwritable-sources = true").unwrap();
        deps.set_writable_sources("b", "$VAR").unwrap();
        assert!(!deps.writable_sources("a", "1.0.0"));
        assert!(deps.writable_sources("b", "1.0.0"));
        assert_eq!(deps.network_list(), "a");
    }
}
