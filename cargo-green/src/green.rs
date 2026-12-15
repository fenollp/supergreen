use std::collections::HashSet;

use anyhow::{Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use cargo_toml::{Manifest, Package};
use serde::{Deserialize, Serialize};

use crate::{
    PKG,
    add::Add,
    all_our_envs::{self, CARGOGREEN_DEPS_NETWORK},
    base_image::{BaseImage, RustBase},
    builder::Builder,
    buildkitd::MIRRORS,
    cache::Cache,
    containerfile::Containerfile,
    deps::Deps,
    dirs::Paths,
    r#final::Final,
    image_uri::{BAD_CHARS, ImageUri},
    redact::Vars,
    remote::Pooled,
    runner::Runner,
    unused::Unused,
};

// from https://github.com/PRQL/prql/pull/3773/files
// [profile.release.package.prql-compiler]
// strip = "debuginfo"
//=> look into how `[profile.release.package.PACKAGE]` settings are propagated

// TODO: cli config / profiles https://github.com/rust-lang/cargo/wiki/Third-party-cargo-subcommands
//   * https://docs.rs/figment/latest/figment/
//   * https://lib.rs/crates/toml_edit
//   * https://github.com/jdrouet/serde-toml-merge
//   * https://crates.io/crates/toml-merge
// https://github.com/cbourjau/cargo-with
// https://github.com/RazrFalcon/cargo-bloat
// https://lib.rs/crates/cargo_metadata
// https://github.com/stormshield/cargo-ft/blob/d4ba5b048345ab4b21f7992cc6ed12afff7cc863/src/package/metadata.rs

// TODO? switch all envs to TOML: cargo --config 'build.rustdocflags = ["--html-in-header", "header.html"]' …

#[doc = include_str!("../docs/configuration.md")]
#[derive(Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default, rename_all = "kebab-case")]
pub(crate) struct Green {
    /// On when cargo -vv / --verbose.
    ///
    /// Cannot be set through environment variables nor TOML
    #[doc(hidden)]
    pub(crate) verbose: bool,

    /// Whether what we print on stdout gets colors, see `coloring::color`.
    ///
    /// Cannot be set through environment variables nor TOML
    #[doc(hidden)]
    pub(crate) color: bool,

    #[doc = envdocs!(CARGOGREEN_RUNNER)]
    pub(crate) runner: Runner,

    /// Snapshot of all envs. Read once at first cargo invocation.
    /// Not passed to wrappers (they read theirs).
    /// Kept out of when logging.
    #[doc(hidden)]
    #[serde(skip)]
    pub(crate) env: Vars,

    /// Various paths
    ///
    /// Cannot be set through environment variables nor TOML
    #[doc(hidden)]
    pub(crate) paths: Paths,

    /// Set when builds reach the remote daemon through the connection pool served by `cargo green`.
    ///
    /// Cannot be set through environment variables nor TOML
    #[doc(hidden)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pool: Option<Pooled>,

    /// Shadow of buildx's state directory, set as `$BUILDX_CONFIG` so builders
    /// we do not manage go through the pool (see `remote::buildx`)
    ///
    /// Cannot be set through environment variables nor TOML
    #[doc(hidden)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) buildx_config: Option<Utf8PathBuf>,

    #[serde(flatten)]
    pub(crate) builder: Builder,

    #[doc = envdocs!(CARGOGREEN_SYNTAX_IMAGE)]
    pub(crate) syntax: ImageUri,

    #[doc = envdocs!(CARGOGREEN_REGISTRY_MIRRORS)]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) registry_mirrors: Vec<String>,

    #[serde(flatten)]
    pub(crate) cache: Cache,

    #[serde(flatten)]
    pub(crate) r#final: Final,

    #[serde(flatten)]
    pub(crate) base: BaseImage,

    #[serde(skip_serializing_if = "Deps::is_empty")]
    pub(crate) deps: Deps,

    #[doc = envdocs!(CARGOGREEN_SET_ENVS)]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) set_envs: Vec<String>,

    #[serde(skip_serializing_if = "Add::is_empty")]
    pub(crate) add: Add,

    #[doc = envdocs!(CARGOGREEN_EXPERIMENT)]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) experiment: Vec<String>,

    #[doc = envdocs!(CARGOGREEN_COMPONENTS)]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) components: Vec<String>,

    /// Settings we don't know of: warned about, for older versions to read newer settings.
    ///
    /// Keep last: gets what other fields don't.
    #[doc(hidden)]
    #[serde(flatten, skip_serializing)]
    pub(crate) unused: Unused,
}

impl Green {
    /// Set by `cargo green`, passed on to its wrappers.
    pub(crate) fn rust_base(&self) -> &RustBase {
        self.base.rust.as_ref().expect("BUG: no Rust base stage")
    }

    /// The base that code built for `target` starts from.
    ///
    /// Code built for the host always starts from the host's base, even when cross compiling:
    /// that way, building it never depends on which `--target` was asked for, and its results
    /// get reused across targets.
    ///
    /// Every other target gets a base of its own, with that target's std installed. Except
    /// custom targets (`.json` files): `rustup` has no std for them, so they get the host's.
    ///
    /// NOTE: a target's base doesn't start `FROM` the host's, even though that would save
    /// installing the toolchain twice:
    /// 1. we mean to ship bases as ready-made images some day,
    /// 2. bases made apart are lighter: neither carries the other's layers.
    pub(crate) fn rust_base_for(&self, target: Option<&str>) -> Result<RustBase> {
        let is_host = |target| self.base.toolchain.as_ref().is_some_and(|t| t.host == target);
        // `cargo --target host-tuple` means the host's target: it reaches us when we read cargo's
        // own arguments (`cargo green fetch --target host-tuple`), as cargo hands its wrappers
        // the actual target instead.
        let is_host = |target| is_host(target) || target == "host-tuple";
        match target.filter(|&t| !is_host(t) && !t.ends_with(".json")) {
            Some(target) => self.make_rust_base(Some(target)),
            None => Ok(self.rust_base().clone()),
        }
    }

    pub(crate) fn new_containerfile(&self) -> Containerfile {
        Containerfile::with_syntax(&self.syntax)
    }

    #[cfg(test)]
    pub(crate) fn with_env<const N: usize, V: Into<String>>(
        &mut self,
        env: [(&str, V); N],
    ) -> &mut Self {
        self.env = env.into_iter().map(|(var, val)| (var.to_owned(), val.into())).collect();
        self
    }

    /// Read an environment variable's value we snapshotted at the start
    pub(crate) fn env(&self, name: &str) -> Option<&str> {
        self.env.get(name).map(String::as_str)
    }

    /// Read an environment variable's value that's reserved for the `Runner`
    pub(crate) fn runner_env(&self, name: &str) -> Option<&str> {
        Runner::envs(&self.env)
            .into_iter()
            .filter_map(|(k, v)| (k == name).then_some(v.as_str()))
            .next()
    }

    /// Reads the out dir path from env
    pub(crate) fn out_dir(&self) -> Option<&Utf8Path> {
        self.env(OUT_DIR!()).map(Into::into)
    }

    /// get_mut for green.cache's fields
    fn cache_setting_from_env(&mut self, name: &str) -> &mut Vec<ImageUri> {
        match name {
            CARGOGREEN_CACHE_FROM_IMAGES!() => &mut self.cache.from_images,
            CARGOGREEN_CACHE_TO_IMAGES!() => &mut self.cache.to_images,
            CARGOGREEN_CACHE_IMAGES!() => &mut self.cache.images,
            _ => unreachable!(),
        }
    }

    // TODO: handle worskpace cfg + merging fields
    pub(crate) fn new_from_env_then_manifest(env: Vars, manifest: &Manifest) -> Result<Self> {
        Self::try_new(manifest, env).map_err(|e| anyhow!("Failed reading {PKG} configuration: {e}"))
    }

    fn try_new(manifest: &Manifest, env: Vars) -> Result<Self> {
        let mut green = Self::default();
        if let Manifest { package: Some(Package { metadata: Some(metadata), .. }), .. } = manifest {
            #[derive(Deserialize, Default)]
            struct GreenMetadata {
                green: Option<Green>,
            }
            if let GreenMetadata { green: Some(from_manifest) } = metadata.clone().try_into()? {
                green = from_manifest;
            }
        }

        green.env = env;

        let unused: Vec<_> = (green.unused.keys(""))
            .chain(green.add.unused.keys("add."))
            .chain(green.deps.unused_keys())
            .collect();
        for key in unused {
            green.warn(&format!(
                "unused manifest key `package.metadata.green.{key}` (may be supported in a future version)"
            ));
        }

        // Settings we compute: never from TOML (nor environment variables)
        let Self { verbose, color, paths, pool, buildx_config, builder, base, .. } = &green;
        let Paths { cargo_home, wroot, host_target_dir, dirs, chitchat_sock } = paths;
        for (set, name) in [
            (*verbose, "verbose"),
            (*color, "color"),
            (*cargo_home != "", "paths.cargo-home"),
            (*wroot != "", "paths.wroot"),
            (host_target_dir.is_some(), "paths.host-target-dir"),
            (dirs.is_some(), "paths.dirs"),
            (chitchat_sock.is_some(), "paths.chitchat-sock"),
            (pool.is_some(), "pool"),
            (buildx_config.is_some(), "buildx-config"),
            (builder.driver.is_some(), "builder-driver"),
            (builder.id.is_some(), "id"),
            (builder.data.is_some(), "data"),
            (base.rust.is_some(), "rust-base"),
            (base.toolchain.is_some(), "toolchain"),
            (base.dist.is_some(), "dist"),
            (base.dist_server.is_some(), "dist-server"),
        ] {
            if set {
                bail!("'{name}' setting cannot be set")
            }
        }

        // Settings only read from environment variables
        for (set, var) in [
            (green.r#final.path.is_some(), CARGOGREEN_FINAL_PATH!()),
            (green.runner != Runner::default(), CARGOGREEN_RUNNER!()),
            (green.builder.name.is_some(), BUILDX_BUILDER!()),
            (green.builder.image.is_some(), CARGOGREEN_BUILDER_IMAGE!()),
            (!green.syntax.is_empty(), CARGOGREEN_SYNTAX_IMAGE!()),
            (!green.experiment.is_empty(), CARGOGREEN_EXPERIMENT!()),
        ] {
            if set {
                bail!("${var} can only be set through the environment variable")
            }
        }

        let var = CARGOGREEN_REGISTRY_MIRRORS!();
        let mut origin = toml_name(var);
        let mut was_reset = false;
        if let Some(val) = green.env(var) {
            origin = format!("${var}");
            if val.is_empty() {
                was_reset = true;
                green.registry_mirrors = vec![];
            } else {
                green.registry_mirrors = parse_csv(val);
            }
        }
        if green.registry_mirrors.len()
            != green.registry_mirrors.iter().collect::<HashSet<_>>().len()
        {
            bail!("{origin} contains duplicates")
        }
        if green.registry_mirrors.is_empty() && !was_reset {
            green.registry_mirrors = MIRRORS.iter().map(ToString::to_string).collect();
        }
        let _ = was_reset;

        for var in [
            CARGOGREEN_CACHE_FROM_IMAGES!(),
            CARGOGREEN_CACHE_TO_IMAGES!(),
            CARGOGREEN_CACHE_IMAGES!(),
        ] {
            let mut origin = toml_name(var);
            if let Some(val) = green.env(var) {
                origin = format!("${var}");
                let val = val
                    .split(',')
                    .map(|x| ImageUri::try_new(x).map_err(|e| anyhow!("{origin} {e}")))
                    .collect::<Result<_>>()?;
                let field = green.cache_setting_from_env(var);
                *field = val;
            }
            let field = green.cache_setting_from_env(var);
            if field.len() != field.iter().collect::<HashSet<_>>().len() {
                bail!("{origin} contains duplicates")
            }
            for item in field {
                if !item.noscheme().contains('/') {
                    bail!("{origin} must contain a registry and namespace: {item:?}")
                }
                if item.tagged() || item.locked() {
                    bail!("{origin} must not contain a tag nor digest: {item:?}")
                }
            }
        }

        let origin = validate_csv(&mut green.add.apk, CARGOGREEN_ADD_APK!(), &green.env)?;
        for f in green.add.apk.iter().filter(|f| !f.contains('=')) {
            green.warn(&format!("config {origin} is missing version constraints on {f:?}"));
        }
        let origin = validate_csv(&mut green.add.apt, CARGOGREEN_ADD_APT!(), &green.env)?;
        for f in green.add.apt.iter().filter(|f| !f.contains('=')) {
            green.warn(&format!("config {origin} is missing version constraints on {f:?}"));
        }

        validate_csv(&mut green.components, CARGOGREEN_COMPONENTS!(), &green.env)?;

        if let Some(val) = green.env.get(CARGOGREEN_DEPS_NETWORK!()) {
            green.deps.set_network(val, CARGOGREEN_DEPS_NETWORK)?;
        }

        let var = CARGOGREEN_BASE_IMAGE!();
        if let Some(val) = green.env(var) {
            green.base.image = val.try_into().map_err(|e| anyhow!("${var} {e}"))?;
        }

        validate_csv(&mut green.set_envs, CARGOGREEN_SET_ENVS!(), &green.env)?;
        if green.set_envs.iter().any(|var| var.starts_with(all_our_envs::PREFIX)) {
            bail!("{origin} contains {}* names", all_our_envs::PREFIX)
        }

        Ok(green)
    }
}

fn env_as_toml(var: &str) -> String {
    var.replace(all_our_envs::PREFIX, "").replace('_', "-").to_lowercase()
}

pub(crate) fn toml_name(var: &str) -> String {
    format!("[metadata.green.{}]", env_as_toml(var))
}

fn parse_csv(val: &str) -> Vec<String> {
    val.split(',').map(ToOwned::to_owned).collect()
}

pub(crate) fn validate_csv(
    field: &mut Vec<String>,
    var: &'static str,
    env: &Vars,
) -> Result<String> {
    let mut origin = toml_name(var);
    if let Some(val) = env.get(var) {
        origin = format!("${var}");
        if val.is_empty() {
            bail!("{origin} is empty")
        }

        *field = parse_csv(val);
    }
    if !field.is_empty() {
        if field.iter().any(|x| x.is_empty() || x.contains(BAD_CHARS) || x.trim() != x) {
            bail!("{origin} contains empty names, whitespace, quotes or bad characters")
        }

        if field.len() != field.iter().collect::<HashSet<_>>().len() {
            bail!("{origin} contains duplicates")
        }
    }
    Ok(origin)
}

#[cfg(test)]
mod test_metadata {
    mod computed {
        use super::super::{Green, Manifest};

        #[test_case::test_case("verbose = true", "verbose")]
        #[test_case::test_case("color = true", "color")]
        #[test_case::test_case("pool = { var = \"DOCKER_HOST\", addr = \"unix:///s\" }", "pool")]
        #[test_case::test_case("builder-driver = \"docker-container\"", "builder-driver")]
        #[test_case::test_case("id = \"abc\"", "id")]
        #[test_case::test_case("data = \"/x\"", "data")]
        #[test_case::test_case(
            "rust-base = { stages = [{ stage = \"rust-x\", script = \"FROM x\" }] }",
            "rust-base"
        )]
        #[test_case::test_case("toolchain = { name = \"x\", host = \"y\" }", "toolchain")]
        #[test_case::test_case("paths = { cargo-home = \"/x\" }", "paths.cargo-home")]
        #[test_case::test_case("paths = { wroot = \"/x\" }", "paths.wroot")]
        #[test_case::test_case("paths = { host-target-dir = \"/x\" }", "paths.host-target-dir")]
        #[test_case::test_case("paths = { chitchat-sock = \"/x.sock\" }", "paths.chitchat-sock")]
        #[test_case::test_case(
            "paths = { dirs = { results = \"/b\", stats = \"/e\", buildkit = \"/c\", var_run = \"/d\" } }",
            "paths.dirs"
        )]
        fn cannot_be_set(setting: &str, name: &str) {
            let manifest = Manifest::from_str(&format!(
                r#"
[package]
name = "test-package"

[package.metadata.green]
{setting}
"#
            ))
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert_eq!(err, format!("'{name}' setting cannot be set"));
        }

        #[test_case::test_case("final-path = \"/x\"", CARGOGREEN_FINAL_PATH!())]
        #[test_case::test_case("runner = \"podman\"", CARGOGREEN_RUNNER!())]
        #[test_case::test_case("builder-name = \"x\"", BUILDX_BUILDER!())]
        #[test_case::test_case("builder-image = \"docker-image://docker.io/x/y\"", CARGOGREEN_BUILDER_IMAGE!())]
        #[test_case::test_case("syntax = \"docker-image://docker.io/x/y\"", CARGOGREEN_SYNTAX_IMAGE!())]
        #[test_case::test_case("experiment = [\"x\"]", CARGOGREEN_EXPERIMENT!())]
        fn only_from_env(setting: &str, var: &str) {
            let manifest = Manifest::from_str(&format!(
                r#"
[package]
name = "test-package"

[package.metadata.green]
{setting}
"#
            ))
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert_eq!(err, format!("${var} can only be set through the environment variable"));
        }
    }

    mod green {
        use super::super::{Green, Manifest};
        use crate::base_image::BaseImage;

        #[test_case::test_matrix(["", "[package.metadata.green]", "[package.metadata.other]"])]
        fn ok(conf: &str) {
            let manifest = Manifest::from_str(&format!(
                r#"
[package]
name = "test-package"

{conf}
"#
            ))
            .unwrap();
            let mut green = Green::try_new(&manifest, [].into()).unwrap();

            assert_eq!(green.base, BaseImage::default());

            assert!(!green.registry_mirrors.is_empty());
            green.registry_mirrors = vec![];

            assert_eq!(green, Green::default());
        }
    }

    mod components {
        use super::super::{Green, Manifest};

        #[test]
        fn ok() {
            let manifest = Manifest::from_str(
                r#"
[package]
name = "test-package"

[package.metadata.green]
components = [ "rust-src", "llvm-tools-preview" ]
"#,
            )
            .unwrap();
            let green = Green::try_new(&manifest, [].into()).unwrap();
            assert_eq!(
                green.components,
                vec!["rust-src".to_owned(), "llvm-tools-preview".to_owned()]
            );
        }

        #[test]
        fn empty_name() {
            let manifest = Manifest::from_str(
                r#"
[package]
name = "test-package"

[package.metadata.green]
components = [ "" ]
"#,
            )
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("empty"), "In: {err}");
        }

        #[test]
        fn quotes() {
            let manifest = Manifest::from_str(
                r#"
[package]
name = "test-package"

[package.metadata.green]
components = [ "'a'" ]
"#,
            )
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("quotes"), "In: {err}");
        }

        #[test]
        fn whitespace() {
            let manifest = Manifest::from_str(
                r#"
[package]
name = "test-package"

[package.metadata.green]
components = [ "a b" ]
"#,
            )
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("space"), "In: {err}");
        }

        #[test]
        fn duplicates() {
            let manifest = Manifest::from_str(
                r#"
[package]
name = "test-package"

[package.metadata.green]
components = [ "a", "b", "a" ]
            "#,
            )
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("duplicates"), "In: {err}");
        }
    }

    mod add {
        use super::super::{Green, Manifest, all_our_envs::CARGOGREEN_ADD_APT};
        use crate::{Vars, green::validate_csv};

        #[test]
        fn ok() {
            let manifest = Manifest::from_str(
                r#"
[package]
name = "test-package"

[package.metadata.green]
add.apt = [ "libpq-dev", "pkg-config" ]
add.apk = [ "libpq-dev", "pkgconf" ]
"#,
            )
            .unwrap();
            let green = Green::try_new(&manifest, [].into()).unwrap();
            assert_eq!(green.add.apt, vec!["libpq-dev".to_owned(), "pkg-config".to_owned()]);
            assert_eq!(green.add.apk, vec!["libpq-dev".to_owned(), "pkgconf".to_owned()]);
        }

        #[test]
        fn empty_var() {
            let vars = Vars::from([(CARGOGREEN_ADD_APT!(), "a=1,,b")]);
            let err =
                validate_csv(&mut vec![], CARGOGREEN_ADD_APT!(), &vars).err().unwrap().to_string();
            assert!(err.contains("empty"), "In: {err}");
            assert!(err.contains(CARGOGREEN_ADD_APT), "In: {err}");
        }

        #[test_case::test_matrix(["apt", "apk"])]
        fn empty_name(setting: &str) {
            let manifest = Manifest::from_str(&format!(
                r#"
[package]
name = "test-package"

[package.metadata.green]
add.{setting} = [ "" ]
"#
            ))
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("empty"), "In: {err}");
        }

        #[test_case::test_matrix(["apt", "apk"])]
        fn quotes(setting: &str) {
            let manifest = Manifest::from_str(&format!(
                r#"
[package]
name = "test-package"

[package.metadata.green]
add.{setting} = [ "'a'" ]
"#
            ))
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("quotes"), "In: {err}");
        }

        #[test_case::test_matrix(["apt", "apk"])]
        fn whitespace(setting: &str) {
            let manifest = Manifest::from_str(&format!(
                r#"
[package]
name = "test-package"

[package.metadata.green]
add.{setting} = [ "a b" ]
"#
            ))
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("space"), "In: {err}");
        }

        #[test_case::test_matrix(["apt", "apk"])]
        fn duplicates(setting: &str) {
            let manifest = Manifest::from_str(&format!(
                r#"
[package]
name = "test-package"

[package.metadata.green]
add.{setting} = [ "a", "b", "a" ]
            "#
            ))
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("duplicates"), "In: {err}");
        }
    }

    mod set_envs {
        use super::super::{Green, Manifest};

        #[test]
        fn ok() {
            let manifest = Manifest::from_str(
                r#"
[package]
name = "test-package"

[package.metadata.green]
set-envs = [ "GIT_AUTH_TOKEN", "TYPENUM_BUILD_CONSTS", "TYPENUM_BUILD_OP" ]
"#,
            )
            .unwrap();
            let green = Green::try_new(&manifest, [].into()).unwrap();
            assert_eq!(
                green.set_envs,
                vec![
                    "GIT_AUTH_TOKEN".to_owned(),
                    "TYPENUM_BUILD_CONSTS".to_owned(),
                    "TYPENUM_BUILD_OP".to_owned()
                ]
            );
        }

        #[test]
        fn empty_var() {
            let manifest = Manifest::from_str(
                r#"
[package]
name = "test-package"

[package.metadata.green]
set-envs = [ "" ]
"#,
            )
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("empty name"), "In: {err}");
        }

        #[test]
        fn quotes() {
            let manifest = Manifest::from_str(
                r#"
[package]
name = "test-package"

[package.metadata.green]
set-envs = [ "'a'" ]
"#,
            )
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("quotes"), "In: {err}");
        }

        #[test]
        fn whitespace() {
            let manifest = Manifest::from_str(
                r#"
[package]
name = "test-package"

[package.metadata.green]
set-envs = [ "A B" ]
"#,
            )
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("space"), "In: {err}");
        }

        #[test]
        fn our_vars() {
            let manifest = Manifest::from_str(
                r#"
[package]
name = "test-package"

[package.metadata.green]
set-envs = [ "CARGOGREEN_LOG" ]
"#,
            )
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("CARGOGREEN"), "In: {err}");
        }

        #[test]
        fn duplicates() {
            let manifest = Manifest::from_str(
                r#"
[package]
name = "test-package"

[package.metadata.green]
set-envs = [ "A", "B", "A" ]
"#,
            )
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("duplicates"), "In: {err}");
        }
    }

    mod base {
        use super::super::{Green, Manifest};
        use crate::{base_image::BaseImage, image_uri::ImageUri};

        #[test]
        fn ok() {
            let manifest = Manifest::from_str(
                r#"
[package]
name = "test-package"

[package.metadata.green]
base-image = "docker-image://docker.io/library/ubuntu:latest"
"#,
            )
            .unwrap();
            let green = Green::try_new(&manifest, [].into()).unwrap();
            let image = ImageUri::std("ubuntu:latest");
            assert_eq!(green.base, BaseImage { image, ..Default::default() });
        }

        #[test]
        fn empty() {
            let manifest = Manifest::from_str(
                r#"
[package]
name = "test-package"

[package.metadata.green]
base-image = ""
"#,
            )
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("scheme"), "In: {err}");
        }

        #[test]
        fn bad_scheme() {
            let manifest = Manifest::from_str(
                r#"
[package]
name = "test-package"

[package.metadata.green]
base-image = "docker.io/library/ubuntu:latest"
"#,
            )
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("scheme"), "In: {err}");
        }

        #[test]
        fn whitespace() {
            let manifest = Manifest::from_str(
                r#"
[package]
name = "test-package"

[package.metadata.green]
base-image = " docker-image://docker.io/library/ubuntu:latest  "
"#,
            )
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("space"), "In: {err}");
        }
    }

    mod cache_images {
        use super::super::{Green, Manifest};
        use crate::image_uri::ImageUri;

        #[test_case::test_matrix(["cache-images", "cache-from-images", "cache-to-images"])]
        fn ok(setting: &str) {
            let manifest = Manifest::from_str(&format!(
                r#"
[package]
name = "test-package"

[package.metadata.green]
{setting} = [
  "docker-image://some-registry.com/dir/image",
  "docker-image://other.registry/dir2/image3",
]
"#,
            ))
            .unwrap();
            let green = Green::try_new(&manifest, [].into()).unwrap();
            assert_eq!(
                match setting {
                    "cache-images" => green.cache.images,
                    "cache-from-images" => green.cache.from_images,
                    "cache-to-images" => green.cache.to_images,
                    _ => unreachable!(),
                },
                vec![
                    ImageUri::try_new("docker-image://some-registry.com/dir/image").unwrap(),
                    ImageUri::try_new("docker-image://other.registry/dir2/image3").unwrap(),
                ]
            );
        }

        #[test_case::test_matrix(["cache-images", "cache-from-images", "cache-to-images"])]
        fn dupes(setting: &str) {
            let manifest = Manifest::from_str(&format!(
                r#"
[package]
name = "test-package"

[package.metadata.green]
{setting} = [
  "docker-image://some-registry.com/dir/image",
  "docker-image://other.registry/dir2/image3",
  "docker-image://some-registry.com/dir/image",
]
"#,
            ))
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("duplicates"), "In: {err}");
        }

        #[test_case::test_matrix(["cache-images", "cache-from-images", "cache-to-images"])]
        fn bad_names(setting: &str) {
            let manifest = Manifest::from_str(&format!(
        r#"
[package]
name = "test-package"

[package.metadata.green]
{setting} = ["docker-image://some-registry.com/dir/image 'docker-image://other.registry/dir2/image3'", ""]
"#,
    ))
    .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("names"), "In: {err}");
        }

        #[test_case::test_matrix(["cache-images", "cache-from-images", "cache-to-images"])]
        fn bad_scheme(setting: &str) {
            let manifest = Manifest::from_str(&format!(
                r#"
[package]
name = "test-package"

[package.metadata.green]
{setting} = ["some-registry.com/dir/image"]
"#,
            ))
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("scheme"), "In: {err}");
        }

        #[test_case::test_matrix(["cache-images", "cache-from-images", "cache-to-images"])]
        fn bad_registry(setting: &str) {
            let manifest = Manifest::from_str(&format!(
                r#"
[package]
name = "test-package"

[package.metadata.green]
{setting} = ["docker-image://image"]
"#,
            ))
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("registry"), "In: {err}");
        }

        #[test_case::test_matrix(["cache-images", "cache-from-images", "cache-to-images"])]
        fn bad_image(setting: &str) {
            let manifest = Manifest::from_str(&format!(
                r#"
[package]
name = "test-package"

[package.metadata.green]
{setting} = ["docker-image://some-registry.com/dir/image:sometag"]
"#,
            ))
            .unwrap();
            let err = Green::try_new(&manifest, [].into()).err().unwrap().to_string();
            assert!(err.contains("tag"), "In: {err}");
        }
    }
}

#[cfg(test)]
mod from_env {
    use anyhow::Result;

    use super::{Green, Manifest};
    use crate::all_our_envs::{CARGOGREEN_BASE_IMAGE, CARGOGREEN_REGISTRY_MIRRORS, find_unknowns};

    const MANIFEST: &str = r#"
[package]
name = "test-package"

[package.metadata.green]
registry-mirrors = [ "from.manifest" ]
add.apt = [ "libpq-dev" ]
set-envs = [ "FROM_MANIFEST" ]
"#;

    fn green<const N: usize>(kvs: [(&str, &str); N]) -> Result<Green> {
        Green::try_new(&Manifest::from_str(MANIFEST).unwrap(), kvs.into())
    }

    #[test]
    fn the_manifest_is_used_when_the_environment_is_silent() {
        let green = green([]).unwrap();
        assert_eq!(green.registry_mirrors, ["from.manifest"]);
        assert_eq!(green.add.apt, ["libpq-dev"]);
        assert_eq!(green.set_envs, ["FROM_MANIFEST"]);
    }

    #[test]
    fn the_environment_overrides_the_manifest() {
        let green = green([
            (CARGOGREEN_REGISTRY_MIRRORS!(), "from.env,other.env"),
            (CARGOGREEN_ADD_APT!(), "libssl-dev"),
            (CARGOGREEN_SET_ENVS!(), "FROM_ENV"),
        ])
        .unwrap();
        assert_eq!(green.registry_mirrors, ["from.env", "other.env"]);
        assert_eq!(green.add.apt, ["libssl-dev"]);
        assert_eq!(green.set_envs, ["FROM_ENV"]);
    }

    #[test]
    fn an_empty_value_resets_rather_than_defaults() {
        assert!(green([(CARGOGREEN_REGISTRY_MIRRORS!(), "")]).unwrap().registry_mirrors.is_empty());

        let bare = Manifest::from_str("[package]\nname = \"p\"\n").unwrap();
        let green = Green::try_new(&bare, [].into()).unwrap();
        assert!(!green.registry_mirrors.is_empty());
    }

    #[test]
    fn errors_name_the_environment_variable_they_came_from() {
        let err = green([(CARGOGREEN_REGISTRY_MIRRORS!(), "dupe,dupe")]).err().unwrap().to_string();
        assert!(err.contains(CARGOGREEN_REGISTRY_MIRRORS), "In: {err}");
        assert!(err.contains("duplicates"), "In: {err}");
    }

    #[test]
    fn cache_images_must_be_bare_registry_paths() {
        for (val, wanted) in [
            ("docker-image://myimage", "registry and namespace"),
            ("docker-image://reg.io/ns/img:tag", "must not contain a tag nor digest"),
            (
                "docker-image://reg.io/ns/img@sha256:27086352fd5e1907ea2b934eb1023f217c5ae087992eb59fde121dce9c9ff21e",
                "must not contain a tag nor digest",
            ),
        ] {
            let err = green([(CARGOGREEN_CACHE_IMAGES!(), val)]).err().unwrap().to_string();
            assert!(err.contains(wanted), "for {val}, In: {err}");
        }
        let green = green([(CARGOGREEN_CACHE_IMAGES!(), "docker-image://reg.io/ns/img")]).unwrap();
        assert_eq!(green.cache.images.len(), 1);
    }

    #[test]
    fn set_envs_may_not_name_our_own_variables() {
        let err = green([(CARGOGREEN_SET_ENVS!(), "CARGOGREEN_RUNNER")]).err().unwrap().to_string();
        assert!(err.contains("CARGOGREEN_"), "In: {err}");
    }

    #[test]
    fn base_image_must_be_a_valid_uri() {
        let err =
            green([(CARGOGREEN_BASE_IMAGE!(), "rust:1.99.0-slim")]).err().unwrap().to_string();
        assert!(err.contains(CARGOGREEN_BASE_IMAGE), "In: {err}");
        assert!(err.contains("scheme"), "In: {err}");

        let green = green([(
            CARGOGREEN_BASE_IMAGE!(),
            "docker-image://docker.io/library/rust:1.99.0-slim",
        )])
        .unwrap();
        assert_eq!(green.base.image.noscheme(), "docker.io/library/rust:1.99.0-slim");
    }

    #[test]
    fn misspelled_variables_are_reported() {
        let env = [
            ("CARGOGREEN_RUNNER", "none"),
            ("CARGOGREEN_ADD_APTT", "typo"),
            ("CARGOGREEN_NONSENSE", "1"),
            ("PATH", "/usr/bin"),
            ("CARGO_PKG_NAME", "p"),
        ]
        .into();
        let mut unknowns = find_unknowns(&env);
        unknowns.sort();
        assert_eq!(unknowns, ["CARGOGREEN_ADD_APTT", "CARGOGREEN_NONSENSE"]);
    }
}

#[cfg(test)]
mod pick_a_base_any_base {
    use anyhow::Result;
    use test_case::test_case;

    use crate::{base_image::BaseImage, green::Green, rustup::Pinned};

    fn green() -> Result<Green> {
        let toolchain = Some(Pinned::parse("1.99.0-x86_64-unknown-linux-gnu")?);
        let mut green = Green {
            base: BaseImage { toolchain, dist: Some(crate::rustup::faked()), ..Default::default() },
            ..Default::default()
        };
        green.base.rust = Some(green.make_rust_base(None)?);
        Ok(green)
    }

    #[test_case(None; "when none is given")]
    #[test_case(Some("x86_64-unknown-linux-gnu"); "for the host")]
    #[test_case(Some("host-tuple"); "for the host by that name")]
    #[test_case(Some("my/target.json"); "for a custom one")]
    fn is_the_host_s(target: Option<&str>) -> Result<()> {
        let green = green()?;
        assert_eq!(&green.rust_base_for(target)?, green.rust_base());
        Ok(())
    }

    #[test_case("aarch64-unknown-linux-gnu"; "arm")]
    #[test_case("armv7-unknown-linux-musleabihf"; "musl")]
    fn has_its_std_otherwise(target: &str) -> Result<()> {
        let green = green()?;
        let base = green.rust_base_for(Some(target))?;
        assert_ne!(base.stage(), green.rust_base().stage());
        let script = base.script();
        let std = format!("-{target}.tar.xz /");
        assert!(script.lines().any(|l| l.contains("/rust-std-") && l.ends_with(&std)), "{script}");
        Ok(())
    }
}

#[cfg(test)]
mod from_the_future {
    use cargo_toml::Manifest;

    use super::Green;

    #[test]
    fn unknown_settings_are_only_unused() {
        let manifest = Manifest::from_str(
            r#"
[package]
name = "test-package"

[package.metadata.green]
set-envs = [ "A" ]
nope = 1
later = { a = true }

[package.metadata.green.add]
apt = [ "x=1" ]
apk-later = [ "y" ]
"#,
        )
        .unwrap();
        let green = Green::try_new(&manifest, [].into()).unwrap();
        assert_eq!(green.set_envs, ["A"]);
        assert_eq!(green.add.apt, ["x=1"]);
        let unused: Vec<_> = (green.unused.keys("")).chain(green.add.unused.keys("add.")).collect();
        assert_eq!(unused, ["later", "nope", "add.apk-later"]);
    }
}
