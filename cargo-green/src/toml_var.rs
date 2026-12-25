//! `$CARGOGREEN_TOML`: settings as `[package.metadata.green]` holds them, without a `Cargo.toml`
//! to write them in (eg. when `cargo green install`-ing). Either TOML, or the path to a file of it.

use anyhow::{Result, anyhow, bail};
use serde::Deserialize;
use toml::{Table, Value, de::ValueDeserializer};

use crate::{all_our_envs::CARGOGREEN_TOML, redact::Vars, sys::fs};

/// Variables that override TOML settings: which of these and `$CARGOGREEN_TOML` would win is
/// anyone's guess, so these never get set along it.
const OVERRIDING: &[&str] = &[
    CARGOGREEN_REGISTRY_MIRRORS!(),
    CARGOGREEN_CACHE_IMAGES!(),
    CARGOGREEN_CACHE_FROM_IMAGES!(),
    CARGOGREEN_CACHE_TO_IMAGES!(),
    CARGOGREEN_BASE_IMAGE!(),
    CARGOGREEN_SET_ENVS!(),
    CARGOGREEN_COMPONENTS!(),
    CARGOGREEN_ADD_APT!(),
    CARGOGREEN_ADD_APK!(),
];

/// The settings `$CARGOGREEN_TOML` holds, if set.
pub(crate) fn read(env: &Vars) -> Result<Option<Value>> {
    let Some(val) = env.get(CARGOGREEN_TOML!()) else { return Ok(None) };

    let along: Vec<_> = env
        .keys()
        .filter(|var| OVERRIDING.contains(&var.as_str()) || var.starts_with(CARGOGREEN_PKG_!()))
        .map(|var| format!("${var}"))
        .collect();
    if !along.is_empty() {
        let along = along.join(", ");
        bail!("{CARGOGREEN_TOML} cannot be set along {along}")
    }

    // Settings are `key = value`s: a path holding neither `=` nor line breaks is no TOML
    let (origin, toml) = if val.contains(['=', '\n']) {
        (CARGOGREEN_TOML.to_owned(), val.to_owned())
    } else {
        let toml = (fs().read_to_string(val.as_str().into()))
            .map_err(|e| anyhow!("{CARGOGREEN_TOML} could not read {val:?}: {e}"))?;
        (format!("{CARGOGREEN_TOML} file {val:?}"), toml)
    };
    let table = if toml.trim_start().starts_with('{') {
        ValueDeserializer::parse(&toml).and_then(Table::deserialize)
    } else {
        toml.parse()
    };
    let table = table.map_err(|e| anyhow!("{origin} is not a TOML table: {e}"))?;
    Ok(Some(Value::Table(table)))
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use cargo_toml::Manifest;
    use test_case::test_case;

    use super::read;
    use crate::{
        all_our_envs::CARGOGREEN_TOML,
        green::Green,
        pkg::Pkgs,
        redact::Vars,
        sys::{Sys, fake::FakeFs},
    };

    const DOCUMENT: &str = "set-envs = [ \"A\" ]\n[pkg.a]\nnetwork = true\n";
    const INLINE: &str = "{ set-envs = [ \"A\" ], pkg = { a = { network = true } } }";

    fn manifest() -> Manifest {
        Manifest::from_str(
            r#"
[package]
name = "test-package"

[package.metadata.green]
set-envs = [ "B" ]
add = { apt = [ "x(=1)" ] }

[package.metadata.green.pkg.a]
network = false
[package.metadata.green.pkg.b]
network = true
"#,
        )
        .unwrap()
    }

    fn green(env: Vars) -> Result<Green> {
        Green::new_from_env_then_manifests(env, &manifest(), None)
    }

    #[test]
    fn unset() {
        assert_eq!(read(&Vars::default()).unwrap(), None);
    }

    #[test_case(DOCUMENT; "a document")]
    #[test_case(INLINE; "an inline table")]
    fn replaces_cargo_toml_settings(val: &str) {
        let green = green(Vars::from([(CARGOGREEN_TOML!(), val)])).unwrap();
        assert_eq!(green.set_envs, ["A"]);
        assert!(green.add.apt.is_empty());
        let pkg: Pkgs = toml::from_str("[a]\nnetwork = true").unwrap();
        assert_eq!(green.pkg, pkg);
    }

    #[test_case(DOCUMENT; "a document")]
    #[test_case(INLINE; "an inline table")]
    fn from_a_file(contents: &str) {
        let fs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        fs.file("/some/green.toml", contents);
        let green = green(Vars::from([(CARGOGREEN_TOML!(), "/some/green.toml")])).unwrap();
        assert_eq!(green.set_envs, ["A"]);
    }

    #[test]
    fn from_no_file() {
        let fs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        let err = read(&Vars::from([(CARGOGREEN_TOML!(), "/nope.toml")])).unwrap_err().to_string();
        assert!(err.starts_with(r#"$CARGOGREEN_TOML could not read "/nope.toml": "#), "{err}");
    }

    #[test_case("a = "; "half a document")]
    #[test_case("{ a = 1 "; "half an inline table")]
    #[test_case("a = 1\n{ b = 2 }"; "both")]
    fn not_toml(val: &str) {
        let err = read(&Vars::from([(CARGOGREEN_TOML!(), val)])).unwrap_err().to_string();
        assert!(err.starts_with("$CARGOGREEN_TOML is not a TOML table: "), "{err}");
    }

    #[test]
    fn not_settings() {
        let err = green(Vars::from([(CARGOGREEN_TOML!(), "set-envs = 1")])).unwrap_err();
        assert!(err.to_string().contains("$CARGOGREEN_TOML "), "{err}");
    }

    #[test_case("CARGOGREEN_SET_ENVS", "A"; "a setting")]
    #[test_case("CARGOGREEN_PKG_A_NETWORK", "true"; "a package setting")]
    fn never_along_overriding_variables(var: &str, val: &str) {
        let env = Vars::from([(CARGOGREEN_TOML!(), INLINE), (var, val)]);
        assert_eq!(
            read(&env).unwrap_err().to_string(),
            format!("{CARGOGREEN_TOML} cannot be set along ${var}")
        );
    }

    #[test]
    fn along_variables_without_toml_settings() {
        let env = Vars::from([(CARGOGREEN_TOML!(), INLINE), ("CARGOGREEN_RUNNER", "none")]);
        assert!(read(&env).unwrap().is_some());
    }
}
