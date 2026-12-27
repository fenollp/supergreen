//! A way to let a crate write into its own sources, per crate.
//!
//! Sources get mounted read-only for compiling a crate, and writable for running its build script
//! (as rustcs it calls may make temp dirs there), though what it writes there gets dropped.
//! Some build scripts write next to their code (eg. `npm install` putting `node_modules`
//! in a crate's `webui/`). A grant copies that crate's sources into the stage running its build
//! script, for `rustc` to then see what got written there. `rustc` mounts them with `rw`, along
//! with that crate's `$OUT_DIR` (eg. tauri's `generate_context!` writes there): what it writes is
//! thrown away once its `RUN` is done. None of this reaches the host's sources.

use crate::green::Green;

impl Green {
    /// What follows the source mounts of the `RUN` calling `rustc` or the build script of this package.
    #[must_use]
    pub(crate) fn sources_mount_flag(&self, pkg_name: &str) -> &'static str {
        if self.writable(pkg_name, &self.cargo_env().pkg_version) { ",rw" } else { "" }
    }

    /// Query what is granted.
    fn writable(&self, name: &str, version: &str) -> bool {
        self.pkg_setting(name, version, |pkg| pkg.writable).unwrap_or_default()
    }
}

#[cfg(test)]
mod who_gets_to_scribble {
    use crate::{
        green::{Computed, Green},
        pkg::{PkgVars, Pkgs},
        redact::Vars,
    };

    fn green<const N: usize>(toml: &str, vars: [(&str, &str); N]) -> Green {
        let pkg: Pkgs = toml::from_str(toml).unwrap();
        let pkg_vars = PkgVars::from_env(&Vars::from(vars)).unwrap();
        Green { pkg, computed: Computed { pkg_vars, ..Default::default() }, ..Default::default() }
    }

    const TOML: &str = r#"
[librqbit]
writable = true
['librqbit@9.0']
writable = false
[openssl-sys]
network = true
"#;

    #[test]
    fn nothing_by_default() {
        assert!(!Green::default().writable("librqbit", "9.1.0"));
    }

    #[test]
    fn from_toml() {
        let green = green(TOML, []);
        assert!(green.writable("librqbit", "9.1.0"));
        assert!(!green.writable("librqbit", "9.0.2"));
        assert!(!green.writable("openssl-sys", "0.9.1"));
    }

    #[test]
    fn unknown_settings_beside_it_are_only_unused() {
        let green = green("[librqbit]\nwritable = true\nlater = 1", []);
        assert_eq!(green.pkg.unused_keys().collect::<Vec<_>>(), ["pkg.librqbit.later"]);
        assert!(green.writable("librqbit", "9.1.0"));
    }

    #[test]
    fn from_variables() {
        let green = green(
            TOML,
            [
                ("CARGOGREEN_PKG_SONGREC_0_8_4_WRITABLE", "true"),
                ("CARGOGREEN_PKG_LIBRQBIT_9_0_WRITABLE", "true"),
                ("CARGOGREEN_PKG_OPENSSL_SYS_NETWORK", "false"),
            ],
        );
        assert!(green.writable("songrec", "0.8.4"));
        assert!(!green.writable("songrec", "0.8.5"));
        assert!(green.writable("librqbit", "9.0.2"));
        // Each setting on its own
        assert!(!green.writable("openssl-sys", "0.9.1"));
    }
}
