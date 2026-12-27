use std::collections::HashSet;

use anyhow::{Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use cargo_toml::Manifest;
use serde::{Deserialize, Serialize};
use toml::{Table, Value};
use url::Url;

use crate::{
    PKG,
    add::{
        Add,
        apt::{Debs, as_dependency},
    },
    all_our_envs::{self, CARGOGREEN_TOML},
    base_image::{BaseImage, RustBase},
    builder::{Builder, Driver},
    buildkitd::MIRRORS,
    cache::Cache,
    challenges::Answers,
    containerfile::Containerfile,
    dirs::Paths,
    r#final::Final,
    image_uri::{BAD_CHARS, ImageUri},
    pkg::{PkgVars, Pkgs},
    redact::Vars,
    remote::Pooled,
    runner::Runner,
    rustup::{Dist, Pinned},
    toml_var,
    unused::{Unused, toml_key},
};

#[doc = include_str!("../docs/configuration.md")]
#[derive(Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default, rename_all = "kebab-case")]
pub(crate) struct Green {
    #[doc = envdocs!(CARGOGREEN_RUNNER)]
    pub(crate) runner: Runner,

    /// Snapshot of all envs. Read once at first cargo invocation.
    /// Not passed to wrappers (they read theirs).
    /// Kept out of when logging.
    #[doc(hidden)]
    #[serde(skip)]
    pub(crate) env: Vars,

    /// What `cargo green` computes for its wrappers: see [`Computed`]
    #[doc(hidden)]
    #[serde(flatten)]
    pub(crate) computed: Computed,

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

    #[serde(skip_serializing_if = "Pkgs::is_empty")]
    pub(crate) pkg: Pkgs,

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

/// What `cargo green` computes and hands to its wrappers (along with the settings): none of it
/// can be set, neither through environment variables nor TOML (see [`Computed::set_key`]).
#[derive(Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default, rename_all = "kebab-case")]
pub(crate) struct Computed {
    /// On when cargo -vv / --verbose.
    pub(crate) verbose: bool,

    /// Whether what we print on stdout gets colors, see `coloring::color`.
    pub(crate) color: bool,
    /// Various paths
    pub(crate) paths: Paths,

    /// Set when builds reach the remote daemon through the connection pool served by `cargo green`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pool: Option<Pooled>,

    /// Shadow of buildx's state directory, set as `$BUILDX_CONFIG` so builders
    /// we do not manage go through the pool (see `remote::buildx`)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) buildx_config: Option<Utf8PathBuf>,

    /// With runners building through `buildctl`: the CLI besides, to manage builders, caches and
    /// images with (`docker` with buildx, or `podman`). See [`Green::cli`]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cli_path: Option<Utf8PathBuf>,

    /// `$CARGOGREEN_PKG_*` settings, which win over `pkg`'s.
    #[serde(skip_serializing_if = "PkgVars::is_empty")]
    pub(crate) pkg_vars: PkgVars,

    /// Shows which driver the configured builder uses.
    ///
    /// Defaults to [Driver::Docker].
    ///
    /// See <https://docs.docker.com/build/drivers/>
    /// * <https://docs.docker.com/build/drivers/docker-container/>
    /// * <https://docs.docker.com/build/drivers/remote/>
    /// * <https://docs.docker.com/build/drivers/kubernetes/>
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "builder-driver")]
    pub(crate) builder_driver: Option<Driver>,

    /// Builder container ID
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "id")]
    pub(crate) builder_id: Option<String>,

    /// Builder container data directory
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "data")]
    pub(crate) builder_data: Option<Utf8PathBuf>,

    /// The toolchain bases install, for wrappers to make the bases of other targets too
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) toolchain: Option<Pinned>,

    /// The toolchain's archives, pinned: bases need them
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dist: Option<Dist>,

    /// Where the toolchain's archives get fetched from, unless [`crate::rustup::DIST_SERVER`]:
    /// the user's `$RUSTUP_DIST_SERVER` (e.g. a mirror), handed to builds as a `--build-arg` (see
    /// [`crate::rustup::dist_block`]). Not passed on to builds' environments.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "dist-server")]
    pub(crate) dist_server: Option<Url>,

    /// The OS packages bases install, pinned (see [`crate::add::apt`]): without them, apt installs
    /// whatever is current
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) debs: Option<Debs>,

    /// Where bases install the toolchain, unless [`crate::base_image::RUSTUP_HOME`]: the host's `$RUSTUP_HOME`,
    /// with experiment `norewrite` (`rustc` writes where std's sources are into what it builds)
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "rustup-home")]
    pub(crate) rustup_home: Option<Utf8PathBuf>,

    /// Builds' `$CARGO_HOME`, unless [`crate::base_image::CARGO_HOME`]: the host's, with experiment `norewrite`
    /// (as rustup sets it for what `cargo` runs, e.g. build scripts)
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "cargo-home")]
    pub(crate) cargo_home: Option<Utf8PathBuf>,

    /// The base stage builds start from, computed from the above and friends
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "rust-base")]
    pub(crate) rust: Option<RustBase>,

    /// What the base's `rustc` answered to challenges, if they were asked (see
    /// [`crate::challenges`])
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) answers: Option<Answers>,
}

impl Computed {
    /// The dotted key of something set, if any: e.g. `paths.cargo-home`
    fn set_key(&self) -> Result<Option<String>> {
        fn diff(key: &str, set: &serde_json::Value, unset: &serde_json::Value) -> Option<String> {
            match (set, unset) {
                (serde_json::Value::Object(set), serde_json::Value::Object(unset)) => {
                    set.iter().find_map(|(k, v)| {
                        let key = if key.is_empty() { k.clone() } else { format!("{key}.{k}") };
                        diff(&key, v, unset.get(k).unwrap_or(&serde_json::Value::Null))
                    })
                }
                (set, unset) => (set != unset).then(|| key.to_owned()),
            }
        }
        let set = serde_json::to_value(self)?;
        let unset = serde_json::to_value(Self::default())?;
        Ok(diff("", &set, &unset))
    }
}

impl Green {
    /// Keys of settings we don't know of, as dotted TOML keys.
    fn unused_keys(&self) -> Vec<String> {
        (self.unused.keys(""))
            .chain(self.add.unused.keys("add."))
            .chain(self.pkg.unused_keys())
            .collect()
    }

    /// Set by `cargo green`, passed on to its wrappers.
    pub(crate) fn rust_base(&self) -> &RustBase {
        self.computed.rust.as_ref().expect("BUG: no Rust base stage")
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
        let is_host = |target| self.computed.toolchain.as_ref().is_some_and(|t| t.host == target);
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

    /// Settings of `manifest`'s `[package.metadata.green]`, inheriting from its workspace's
    /// `[workspace.metadata.green]` (in `root`, when not `manifest`), then environment variables'.
    pub(crate) fn new_from_env_then_manifests(
        env: Vars,
        manifest: &Manifest,
        root: Option<&Manifest>,
    ) -> Result<Self> {
        Self::try_new_under(manifest, root, env)
            .map_err(|e| anyhow!("Failed reading {PKG} configuration: {e}"))
    }

    #[cfg(test)]
    fn try_new(manifest: &Manifest, env: Vars) -> Result<Self> {
        Self::try_new_under(manifest, None, env)
    }

    fn try_new_under(manifest: &Manifest, root: Option<&Manifest>, env: Vars) -> Result<Self> {
        // $CARGOGREEN_TOML replaces Cargo.toml's settings: merging both would blur which is in use
        let (settings, unused) = match toml_var::read(&env)? {
            Some(settings) => {
                let settings = inherited(settings, None, CARGOGREEN_TOML)?;
                let green: Self =
                    settings.clone().try_into().map_err(|e| anyhow!("{CARGOGREEN_TOML} {e}"))?;
                let unused = green.unused_keys().into_iter();
                (
                    Some(settings),
                    unused.map(|key| format!("unused key `{key}` in {CARGOGREEN_TOML}")).collect(),
                )
            }
            None => manifests_settings(manifest, root.unwrap_or(manifest))?,
        };
        let mut green: Self = settings.map(Value::try_into).transpose()?.unwrap_or_default();

        green.env = env;

        for unused in unused {
            green.warn(&format!("{unused} (may be supported in a future version)"));
        }

        // Settings we compute: never from TOML (nor environment variables)
        if let Some(name) = green.computed.set_key()? {
            bail!("'{name}' setting cannot be set")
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
        if let Some((package, dependency)) =
            green.add.apt.iter().find_map(|p| Some((p, as_dependency(p)?)))
        {
            bail!(
                "{origin} takes dependencies' syntax, as `apt-get satisfy` does: {dependency:?}, not {package:?}"
            )
        }
        for f in green.add.apt.iter().filter(|f| !f.contains('=')) {
            green.warn(&format!("config {origin} is missing version constraints on {f:?}"));
        }

        validate_csv(&mut green.components, CARGOGREEN_COMPONENTS!(), &green.env)?;

        green.computed.pkg_vars = PkgVars::from_env(&green.env)?;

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

/// Settings of `manifest`'s `[package.metadata.green]`, inheriting from `[workspace.metadata.green]`
/// of `root` as cargo members do from their workspace: only what says `workspace = true`.
/// As with cargo, the workspace's apply to nothing by themselves: a virtual manifest has none.
/// With what each has that's unused.
///
/// See <https://doc.rust-lang.org/cargo/reference/workspaces.html#the-package-table>
fn manifests_settings(
    manifest: &Manifest,
    root: &Manifest,
) -> Result<(Option<Value>, Vec<String>)> {
    fn green(metadata: Option<&Value>) -> Option<&Value> {
        metadata.and_then(|metadata| metadata.get("green"))
    }
    let in_workspace = green(root.workspace.as_ref().and_then(|ws| ws.metadata.as_ref()));
    let in_package = green(manifest.package.as_ref().and_then(|pkg| pkg.metadata.as_ref()));

    let mut unused = vec![];
    let mut checked = |settings: Value, table: &str| -> Result<Value> {
        let settings = inherited(settings, None, &format!("{table}.metadata.green"))?;
        let green: Green =
            settings.clone().try_into().map_err(|e| anyhow!("[{table}.metadata.green] {e}"))?;
        let keys = green.unused_keys().into_iter();
        unused
            .extend(keys.map(|key| format!("unused manifest key `{table}.metadata.green.{key}`")));
        Ok(settings)
    };

    let in_workspace = in_workspace.cloned().map(|ws| checked(ws, "workspace")).transpose()?;
    let workspace = || Some((in_workspace.as_ref(), "workspace.metadata.green".to_owned()));
    let settings = in_package
        .map(|settings| inherited(settings.clone(), workspace(), "package.metadata.green"))
        .transpose()?
        .map(|settings| checked(settings, "package"))
        .transpose()?;
    Ok((settings, unused))
}

/// What a workspace has at some place (named), to inherit from.
type Inheritable<'a> = Option<(Option<&'a Value>, String)>;

/// `value` (at `at`) with each of its `{ workspace = true }` replaced by what `workspace` has
/// in that place. With no `workspace` to inherit from at all, these are errors.
///
/// Keys written along `workspace = true` replace those of an inherited table.
fn inherited(value: Value, workspace: Inheritable<'_>, at: &str) -> Result<Value> {
    let Value::Table(mut table) = value else { return Ok(value) };
    let Some(&Value::Boolean(inherits)) = table.get("workspace") else {
        return Ok(Value::Table(each_inherited(table, workspace, at)?));
    };
    if !inherits {
        bail!("`{at}.workspace` cannot be false")
    }
    let _ = table.remove("workspace");
    let Some((inheritable, ws_at)) = workspace.clone() else {
        bail!("`{at}` can't be inherited: there's no workspace to inherit from")
    };
    let Some(inheritable) = inheritable else {
        bail!("`{at}` can't be inherited: `{ws_at}` isn't set")
    };
    if table.is_empty() {
        return Ok(inheritable.clone());
    }
    let Value::Table(mut base) = inheritable.clone() else {
        bail!("`{at}` can't be inherited along other keys: `{ws_at}` isn't a table")
    };
    base.extend(each_inherited(table, workspace, at)?);
    Ok(Value::Table(base))
}

fn each_inherited(table: Table, workspace: Inheritable<'_>, at: &str) -> Result<Table> {
    table
        .into_iter()
        .map(|(key, value)| {
            let key_at = toml_key(&key);
            let ws = workspace
                .as_ref()
                .map(|(ws, ws_at)| (ws.and_then(|ws| ws.get(&key)), format!("{ws_at}.{key_at}")));
            Ok((key, inherited(value, ws, &format!("{at}.{key_at}"))?))
        })
        .collect()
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
        #[test_case::test_case(
            "toolchain = { name = \"x\", host = \"y\", installed = \"z\" }",
            "toolchain"
        )]
        #[test_case::test_case("answers = { yes = [] }", "answers")]
        #[test_case::test_case("debs = { arch = \"amd64\", debs = [] }", "debs")]
        #[test_case::test_case("cli-path = \"/usr/bin/docker\"", "cli-path")]
        #[test_case::test_case(
            "pool = { var = \"DOCKER_HOST\", addr = \"unix:///x.sock\" }",
            "pool"
        )]
        #[test_case::test_case("rustup-home = \"/x\"", "rustup-home")]
        #[test_case::test_case("cargo-home = \"/x\"", "cargo-home")]
        #[test_case::test_case("paths = { cargo-home = \"/x\" }", "paths.cargo-home")]
        #[test_case::test_case("paths = { wroot = \"/x\" }", "paths.wroot")]
        #[test_case::test_case("paths = { host-target-dir = \"/x\" }", "paths.host-target-dir")]
        #[test_case::test_case("paths = { chitchat-sock = \"/x.sock\" }", "paths.chitchat-sock")]
        #[test_case::test_case("paths = { norewrite = true }", "paths.norewrite")]
        #[test_case::test_case(
            "paths = { dirs = { results = \"/b\", cas = \"/a\", unpacked = \"/g\", picked = \"/i\", stats = \"/e\", answers = \"/f\", buildkit = \"/c\", debs = \"/h\", var_run = \"/d\" } }",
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
            assert_eq!(green.base, BaseImage { image });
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
            ("CARGOGREEN_PKG_A_NETWORK", "true"),
            ("CARGOGREEN_PKGS", "typo"),
            ("PATH", "/usr/bin"),
            ("CARGO_PKG_NAME", "p"),
        ]
        .into();
        let mut unknowns = find_unknowns(&env);
        unknowns.sort();
        assert_eq!(unknowns, ["CARGOGREEN_ADD_APTT", "CARGOGREEN_NONSENSE", "CARGOGREEN_PKGS"]);
    }
}

#[cfg(test)]
mod pick_a_base_any_base {
    use anyhow::Result;
    use test_case::test_case;

    use crate::{
        green::{Computed, Green},
        rustup::Pinned,
    };

    fn green() -> Result<Green> {
        let toolchain = Some(Pinned::parse("1.99.0-x86_64-unknown-linux-gnu")?);
        let mut green = Green {
            computed: Computed {
                toolchain,
                dist: Some(crate::rustup::faked()),
                ..Default::default()
            },
            ..Default::default()
        };
        green.computed.rust = Some(green.make_rust_base(None)?);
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
apt = [ "x(=1)" ]
apk-later = [ "y" ]
"#,
        )
        .unwrap();
        let green = Green::try_new(&manifest, [].into()).unwrap();
        assert_eq!(green.set_envs, ["A"]);
        assert_eq!(green.add.apt, ["x(=1)"]);
        assert_eq!(green.unused_keys(), ["later", "nope", "add.apk-later"]);
    }

    /// `apt-get satisfy` finds no package named `x=1`, and doesn't say so.
    #[test]
    fn apt_packages_are_in_dependencies_syntax() {
        let manifest = |apt: &str| {
            let toml =
                format!("[package]\nname = \"t\"\n[package.metadata.green.add]\napt = [ {apt:?} ]");
            Manifest::from_str(&toml).unwrap()
        };
        let (bad, good) = ("libssl-dev=3.5.5-1~deb13u2", "libssl-dev(=3.5.5-1~deb13u2)");
        let err = Green::try_new(&manifest(bad), [].into()).unwrap_err().to_string();
        assert!(err.contains(&format!("{good:?}, not {bad:?}")), "{err}");
        assert_eq!(Green::try_new(&manifest(good), [].into()).unwrap().add.apt, [good]);

        let env = [("CARGOGREEN_ADD_APT".to_owned(), format!("ok,{bad}"))].into_iter().collect();
        let err = Green::try_new(&manifest(good), env).unwrap_err().to_string();
        assert!(err.contains("$CARGOGREEN_ADD_APT takes dependencies' syntax"), "{err}");
    }
}

#[cfg(test)]
mod as_with_workspaces {
    use cargo_toml::Manifest;
    use test_case::test_case;

    use super::{Green, manifests_settings};
    use crate::pkg::Pkgs;

    const ROOT: &str = r#"
[workspace]
members = [ "member" ]

[workspace.metadata.green]
set-envs = [ "A" ]
add.apt = [ "x(=1)" ]
components = [ "rust-src" ]
[workspace.metadata.green.pkg.a]
network = true
[workspace.metadata.green.pkg.b]
network = true
"#;

    const MEMBER: &str = r#"
[package]
name = "member"

[package.metadata.green]
set-envs = [ "B" ]
components.workspace = true
add.apk = [ "y=2" ]
add.apt.workspace = true
[package.metadata.green.pkg.a]
workspace = true
[package.metadata.green.pkg.c]
network = true
"#;

    fn pkgs(toml: &str) -> Pkgs {
        toml::from_str(toml).unwrap()
    }

    fn manifests(member: &str) -> (Manifest, Manifest) {
        (Manifest::from_str(ROOT).unwrap(), Manifest::from_str(member).unwrap())
    }

    #[test]
    fn a_member_inherits_what_says_so() {
        let (root, member) = manifests(MEMBER);
        let green = Green::try_new_under(&member, Some(&root), [].into()).unwrap();
        assert_eq!(green.set_envs, ["B"]);
        assert_eq!(green.components, ["rust-src"]);
        assert_eq!(
            (green.add.apt.as_slice(), green.add.apk.as_slice()),
            (&["x(=1)".to_owned()][..], &["y=2".to_owned()][..])
        );
        assert_eq!(green.pkg, pkgs("[a]\nnetwork = true\n[c]\nnetwork = true"));
    }

    #[test]
    fn and_nothing_else() {
        let (root, member) = manifests("[package]\nname = \"member\"\n[package.metadata.green]");
        let green = Green::try_new_under(&member, Some(&root), [].into()).unwrap();
        assert_eq!(green, Green::try_new(&member, [].into()).unwrap());
        assert!(green.set_envs.is_empty() && green.pkg.is_empty());
    }

    #[test]
    fn a_member_inherits_it_all() {
        let (root, member) =
            manifests("[package]\nname = \"member\"\n[package.metadata.green]\nworkspace = true");
        let green = Green::try_new_under(&member, Some(&root), [].into()).unwrap();
        assert_eq!(
            (green.set_envs, green.components),
            (vec!["A".to_owned()], vec!["rust-src".to_owned()])
        );
        assert_eq!(green.pkg, pkgs("[a]\nnetwork = true\n[b]\nnetwork = true"));
    }

    #[test]
    fn a_root_package_inherits_too() {
        let both = format!("{ROOT}\n{}", MEMBER.replace("\"member\"", "\"root\""));
        let green = Green::try_new(&Manifest::from_str(&both).unwrap(), [].into()).unwrap();
        assert_eq!(green.set_envs, ["B"]);
        assert_eq!(green.components, ["rust-src"]);
        assert_eq!(green.pkg, pkgs("[a]\nnetwork = true\n[c]\nnetwork = true"));
    }

    #[test]
    fn a_virtual_workspace_has_none() {
        let green = Green::try_new(&Manifest::from_str(ROOT).unwrap(), [].into()).unwrap();
        assert!(green.set_envs.is_empty() && green.pkg.is_empty());
    }

    #[test]
    fn keys_along_override_an_inherited_table() {
        let toml = "[package.metadata.green.pkg.b]\nworkspace = true\nnetwork = false";
        let (root, member) = manifests(&format!("{MEMBER}\n{toml}"));
        let green = Green::try_new_under(&member, Some(&root), [].into()).unwrap();
        let expected = "[a]\nnetwork = true\n[b]\nnetwork = false\n[c]\nnetwork = true";
        assert_eq!(green.pkg, pkgs(expected));

        let toml = "[package.metadata.green.add]\nworkspace = true\napk = [ \"z\" ]";
        let (root, member) = manifests(&format!("{}\n{toml}", MEMBER.replace("add.", "#")));
        let green = Green::try_new_under(&member, Some(&root), [].into()).unwrap();
        assert_eq!(
            (green.add.apt, green.add.apk),
            (vec!["x(=1)".to_owned()], vec!["z".to_owned()])
        );
    }

    #[test]
    fn variables_still_win() {
        let (root, member) = manifests(MEMBER);
        let env = [(CARGOGREEN_COMPONENTS!(), "llvm-tools")].into();
        let green = Green::try_new_under(&member, Some(&root), env).unwrap();
        assert_eq!(green.components, ["llvm-tools"]);
    }

    #[test_case("[package.metadata.green.experiment]\nworkspace = true", "`package.metadata.green.experiment` can't be inherited: `workspace.metadata.green.experiment` isn't set"; "not in the workspace")]
    #[test_case("[package.metadata.green.set-envs]\nworkspace = true\nnope = 1", "`package.metadata.green.set-envs` can't be inherited along other keys: `workspace.metadata.green.set-envs` isn't a table"; "along a list")]
    #[test_case("[package.metadata.green.registry-mirrors]\nworkspace = false", "`package.metadata.green.registry-mirrors.workspace` cannot be false"; "false")]
    fn bad_inheritance(toml: &str, err: &str) {
        let member = MEMBER.replace("set-envs = [ \"B\" ]\n", "");
        let (root, member) = manifests(&format!("{member}\n{toml}"));
        let got = Green::try_new_under(&member, Some(&root), [].into()).unwrap_err().to_string();
        assert!(got.ends_with(err), "{got}");
    }

    #[test]
    fn nothing_to_inherit_from() {
        let member = Manifest::from_str(MEMBER).unwrap();
        let err = Green::try_new(&member, [].into()).unwrap_err().to_string();
        let expected = "`package.metadata.green.components` can't be inherited: `workspace.metadata.green.components` isn't set";
        assert!(err.ends_with(expected), "{err}");
        let root = format!("{ROOT}[workspace.metadata.green.pkg.d]\nworkspace = true");
        let err = Green::try_new(&Manifest::from_str(&root).unwrap(), [].into());
        let err = err.unwrap_err().to_string();
        let expected = "`workspace.metadata.green.pkg.d` can't be inherited: there's no workspace to inherit from";
        assert!(err.ends_with(expected), "{err}");
    }

    #[test]
    fn cargogreen_toml_replaces_both() {
        let (root, member) = manifests(MEMBER);
        let env = [(CARGOGREEN_TOML!(), "set-envs = [ \"C\" ]")].into();
        let green = Green::try_new_under(&member, Some(&root), env).unwrap();
        assert_eq!(green.set_envs, ["C"]);
        assert!(green.components.is_empty() && green.pkg.is_empty());

        let env = [(CARGOGREEN_TOML!(), "components.workspace = true")].into();
        let err = Green::try_new_under(&member, Some(&root), env).unwrap_err().to_string();
        assert!(
            err.ends_with(
                "`$CARGOGREEN_TOML.components` can't be inherited: there's no workspace to inherit from"
            ),
            "{err}"
        );
    }

    #[test]
    fn unused_keys_tell_which_table() {
        let root = Manifest::from_str(&format!("{ROOT}later = 1")).unwrap();
        let member = Manifest::from_str(&format!("{MEMBER}nope = 2")).unwrap();
        let (_, unused) = manifests_settings(&member, &root).unwrap();
        assert_eq!(
            unused,
            [
                "unused manifest key `workspace.metadata.green.pkg.b.later`",
                "unused manifest key `package.metadata.green.pkg.c.nope`",
            ]
        );
    }

    #[test]
    fn errors_tell_which_table() {
        let root =
            Manifest::from_str("[workspace]\n[workspace.metadata.green]\nset-envs = 1").unwrap();
        let err =
            Green::try_new_under(&Manifest::from_str(MEMBER).unwrap(), Some(&root), [].into());
        let err = err.unwrap_err().to_string();
        assert!(err.starts_with("[workspace.metadata.green] "), "{err}");
    }
}
