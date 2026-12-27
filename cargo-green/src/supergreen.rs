use core::str;
use std::{env, io::Cursor, process::Stdio};

use anyhow::{Error, Result, bail};
use camino::Utf8PathBuf;
use clap::{Args, Parser, Subcommand};
use futures::stream::{StreamExt, TryStreamExt, iter};
use serde_jsonlines::AsyncBufReadJsonLines;
use termimad::MadSkin;
use tokio::io::BufReader;

use crate::{
    PKG, REPO, VSN,
    all_our_envs::{BUILDKIT_HOST, CARGOGREEN_RUNNER},
    doctor,
    green::Green,
    image_uri::ImageUri,
    proxies::redact_inspected,
    remote::RemoteDaemon,
    runner_limits::reserve_for,
    wrap::safeify,
};

macro_rules! description {
    () => {
        env!("CARGO_PKG_DESCRIPTION")
    };
}

#[derive(Parser, Debug)]
#[command(
    name = "cargo",
    bin_name = "cargo",
    version = VSN,
    about = description!(),
)]
struct Cli {
    #[command(subcommand)]
    cli: Option<GreenCli>,
}

#[derive(Subcommand, Debug)]
enum GreenCli {
    Green {
        #[command(subcommand)]
        sub: Option<SupergreenCli>,
    },
}

#[derive(Subcommand, Debug)]
enum SupergreenCli {
    Supergreen {
        #[command(subcommand)]
        sub: Option<Supergreen>,
    },
}

#[derive(Subcommand, Debug)]
enum Supergreen {
    /// Create required symlinks
    Setup,

    /// Show used values (optionally filtered to given env names)
    Env {
        #[arg(value_name = "ENV")]
        vars: Vec<String>,

        #[command(flatten)]
        at: ManifestPath,
    },

    /// Documentation of said values (optionally filtered)
    Doc {
        #[arg(value_name = "ENV")]
        vars: Vec<String>,

        #[command(flatten)]
        at: ManifestPath,
    },

    /// Show base stage in use
    ShowRustBase {
        #[command(flatten)]
        at: ManifestPath,
    },

    /// Where the builder keeps its data
    #[command(hide = true)]
    SyncData,

    /// Push cache image (all tags)
    Push,

    /// Manage local/remote builder
    Builder {
        #[command(subcommand)]
        sub: Option<BuilderSub>,
    },

    /// Diagnose setup, runners, cache dirs, sockets and the builder
    Doctor,
}

/// Which package's settings to read, as with cargo's own subcommands
#[derive(Args, Debug)]
struct ManifestPath {
    /// Path to Cargo.toml
    ///
    /// Read along cargo's other arguments: see `workspace.rs`.
    #[arg(long, value_name = "PATH")]
    manifest_path: Option<Utf8PathBuf>,
}

#[derive(Subcommand, Debug)]
enum BuilderSub {
    /// Create the builder $BUILDX_BUILDER names (by default: the managed one), with its own data
    Create,
    /// Remove the builder (keeps state unless --clean)
    Rm {
        #[arg(long)]
        clean: bool,
    },
    /// Remove then recreate the builder (keeps state unless --clean)
    Recreate {
        #[arg(long)]
        clean: bool,
    },
}

// TODO: tune logging verbosity https://docs.rs/clap-verbosity-flag/latest/clap_verbosity_flag/

// TODO: cli for stats (cache hit/miss/size/age/volume, existing available/selected runners, disk usage/free)

//TODO: cli shows builder's jaeger: BUILDX_BUILDER=supergreen docker buildx history trace --addr 127.0.0.1:5452

// TODO: short-hand command to show builder logs cf https://docs.docker.com/engine/daemon/logs/

pub(crate) async fn main(
    mut green: Green,
    remote: Option<&RemoteDaemon>,
    appmt: Option<Error>,
) -> Result<()> {
    let Cli {
        cli: Some(GreenCli::Green { sub: Some(SupergreenCli::Supergreen { sub: Some(cmd) }) }),
    } = Cli::try_parse()?
    else {
        unreachable!()
    };

    if !green.has_cli() && matches!(cmd, Supergreen::Push) {
        bail!(
            "This command needs docker or podman (with {CARGOGREEN_RUNNER}=buildkit: docker with buildx), and no {BUILDKIT_HOST} with buildctl, yet {CARGOGREEN_RUNNER}={}",
            green.runner
        )
    }
    if !green.runner.is_buildkit() && matches!(cmd, Supergreen::Builder { sub: None }) {
        bail!("This command needs a BuildKit runner, yet {CARGOGREEN_RUNNER}={}", green.runner)
    }
    if !green.has_builders() && matches!(cmd, Supergreen::Builder { sub: Some(_) }) {
        bail!(
            "This command needs docker's buildx (with {CARGOGREEN_RUNNER}=buildkit too, and no {BUILDKIT_HOST}), yet {CARGOGREEN_RUNNER}={}",
            green.runner
        )
    }

    match cmd {
        Supergreen::Setup => { /* done during Green init */ }
        Supergreen::Env { vars, at: _ } => green.envs(vars)?,
        Supergreen::Doc { vars, at: _ } => green.docs(vars)?,
        Supergreen::ShowRustBase { at: _ } => print!("{}", green.rust_base().script()),
        Supergreen::SyncData => sync_data(&green),
        Supergreen::Push => green.push().await?,
        Supergreen::Builder { sub: None } => println!("{}", green.inspect_builder().await?),
        Supergreen::Builder { sub: Some(BuilderSub::Create) } => {
            green.create_new_builder(remote, reserve_for(&green)).await?
        }
        Supergreen::Builder { sub: Some(BuilderSub::Rm { clean }) } => {
            green.rm_builder(!clean).await?
        }
        Supergreen::Builder { sub: Some(BuilderSub::Recreate { clean }) } => {
            green.recreate_builder(!clean, remote).await?
        }
        Supergreen::Doctor => doctor::main(green, appmt).await?,
    }
    Ok(())
}

pub(crate) fn just_help() -> bool {
    use GreenCli::Green;
    use clap::error::ErrorKind;

    match Cli::try_parse() {
        Ok(Cli { cli: Some(Green { sub: Some(SupergreenCli::Supergreen { sub: None }) }) }) => true,
        Err(e) if e.kind() == ErrorKind::DisplayHelp => true,
        _ => false,
    }
}

#[must_use]
fn subcommand() -> Option<Supergreen> {
    use GreenCli::Green;

    match Cli::try_parse() {
        Ok(Cli { cli: Some(Green { sub: Some(SupergreenCli::Supergreen { sub }) }) }) => sub,
        _ => None,
    }
}

/// Whether we're to create the builder `$BUILDX_BUILDER` names: it isn't expected to exist yet.
#[must_use]
pub(crate) fn creating_builder() -> bool {
    matches!(subcommand(), Some(Supergreen::Builder { sub: Some(BuilderSub::Create) }))
}

/// Whether what we're to do uses the base: pinning its packages may run a build.
#[must_use]
pub(crate) fn needs_base() -> bool {
    matches!(subcommand(), None | Some(Supergreen::ShowRustBase { .. }))
}

/// Whether we're to report on what's wrong: nothing should stop us from starting up.
#[must_use]
pub(crate) fn doctoring() -> bool {
    matches!(subcommand(), Some(Supergreen::Doctor))
}

/// TODO: replace with non-hackish way eg. local cache backend
fn sync_data(green: &Green) {
    if let Some(ref data) = green.computed.builder_data {
        println!("{data}");
    }
}

//TODO: util to inspect + clear (+ push) build cache: docker buildx du --verbose
//TODO: prune command (use filters) https://github.com/docker/buildx/pull/2473
//      ~ 🤖 docker buildx du --verbose --filter type=frontend
// ID:     peng2elrcincm360vextha1zz
// Created at: 2025-03-30 16:26:19.48787607 +0000 UTC
// Mutable:    false
// Reclaimable:    true
// Shared:     false
// Size:       0B
// Description:    pulled from docker.io/docker/dockerfile:1@sha256:4c68376a702446fc3c79af22de146a148bc3367e73c25a5803d453b6b3f722fb
// Usage count:    1
// Last used:  2 days ago
// Type:       frontend
//      ~ 🤖 docker buildx du --verbose --filter type=source.git.checkout
// ID:     9serb7k61zusy8vf6x7k4yp2f
// Created at: 2025-03-30 16:26:22.145481847 +0000 UTC
// Mutable:    true
// Reclaimable:    true
// Shared:     false
// Size:       41.58kB
// Description:    git snapshot for https://github.com/fenollp/buildxargs.git#df9b810011cd416b8e3fc02911f2f496acb8475e
// Usage count:    1
// Last used:  2 days ago
// Type:       source.git.checkout

pub(crate) fn help() {
    println!(
        "{PKG} v{VSN}

        {description}

    {REPO}

{usage}
",
        description = description!(),
        usage = include_str!("../docs/usage.md").trim().replace("```shell", "").replace("```", ""),
    );
}

impl Green {
    /// What `docker buildx inspect` says of the builder in use, or without buildx builders
    /// what `buildctl debug workers` says of the daemon builds go to
    pub(crate) async fn inspect_builder(&self) -> Result<String> {
        assert!(!self.runner.is_none(), "inspect_builder() called with Runner::None");
        let mut cmd = if self.has_builders() {
            let mut cmd = self.cli()?;
            cmd.args(["buildx", "inspect"]);
            cmd
        } else {
            let mut cmd = self.cmd()?;
            self.buildctl_global_args(&mut cmd);
            cmd.args(["debug", "workers", "--verbose"]);
            cmd
        };

        let (succeeded, stdout, stderr) = cmd.exec().await?;
        if !succeeded {
            let stderr = String::from_utf8_lossy(&stderr);
            bail!("BUG: failed to inspect builder: {stderr}")
        }

        Ok(redact_inspected(&String::from_utf8_lossy(&stdout)))
    }

    async fn rm_builder(&mut self, keep_state: bool) -> Result<()> {
        let Some(name) = self.builder.name.clone() else { return Ok(()) };
        self.remove_builder(&name, keep_state).await?;
        Ok(())
    }

    async fn recreate_builder(
        &mut self,
        keep_state: bool,
        remote: Option<&RemoteDaemon>,
    ) -> Result<()> {
        let Some(name) = self.builder.name.clone() else { return Ok(()) };
        let ours = self.managed(remote);
        let proxies = self.builder_proxies(&ours, remote);
        let prepared = self.prepare_builder(&name, &ours, &proxies, reserve_for(self)).await?;
        self.remove_builder(&name, keep_state).await?;
        self.create_builder(prepared).await?;
        println!("{}", self.inspect_builder().await?);
        Ok(())
    }
}

impl Green {
    // TODO: make it work for podman: https://github.com/containers/podman/issues/2369
    // TODO: have fun with https://github.com/console-rs/indicatif
    async fn push(&self) -> Result<()> {
        for img in self.cache.to_images.iter().chain(self.cache.images.iter()) {
            let img = img.noscheme();
            let tags = all_tags_of(self, img).await?;

            async fn do_push(green: &Green, tag: String, img: &str) -> Result<()> {
                println!("Pushing {img}:{tag}...");
                assert!(!green.runner.is_none(), "do_push() called with Runner::None");
                let mut cmd = green.cli()?;
                cmd.arg("push")
                    .arg(format!("{img}:{tag}"))
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());

                if let Ok(mut o) = cmd.spawn()
                    && let Ok(o) = o.wait().await
                    && o.success()
                {
                    println!("Pushing {img}:{tag}... done!");
                    return Ok(());
                }
                bail!("Pushing {img}:{tag} failed!")
            }

            iter(tags)
                .map(|tag| do_push(self, tag, img))
                .buffer_unordered(10)
                .try_collect::<()>()
                .await?;
        }
        Ok(())
    }
}

// TODO: test with known tags
// TODO: test docker.io/ prefix bug for the future
async fn all_tags_of(green: &Green, img: &str) -> Result<Vec<String>> {
    // NOTE: https://github.com/moby/moby/issues/47809
    //   Meanwhile: just drop docker.io/ prefix
    assert!(!green.runner.is_none(), "all_tags_of() called with Runner::None");
    let mut cmd = green.cli()?;
    cmd.args(["image", "ls", "--format=json"]);
    cmd.arg(format!("--filter=reference={}:*", img.trim_start_matches("docker.io/")));

    let (succeeded, stdout, stderr) = cmd.exec().await?;
    if !succeeded {
        let stderr = String::from_utf8_lossy(&stderr);
        bail!("Failed to list tags of image {img}: {stderr}")
    }
    let stdout = String::from_utf8_lossy(&stdout);

    Ok(BufReader::new(Cursor::new(stdout.to_string()))
        .json_lines()
        .filter_map(|x| async move { x.ok() })
        .filter_map(|x: serde_json::Value| async move {
            x.get("Tag").and_then(|x| x.as_str().map(ToOwned::to_owned))
        })
        .collect()
        .await)
}

fn csv(xs: &[String]) -> Option<String> {
    (!xs.is_empty()).then(|| xs.join(","))
}

fn csv_uris(xs: &[ImageUri]) -> Option<String> {
    csv(&xs.iter().map(ToString::to_string).collect::<Vec<_>>())
}

macro_rules! var {
    ($env:ident, $repr:expr) => {
        ($env!().to_owned(), envdocs!($env), $repr)
    };
    ($env:ident, $then:literal, $repr:expr) => {
        ($env!().to_owned(), envdocs!($env, $then), $repr)
    };
}

pub(crate) fn all_envs(green: &Green) -> Vec<(String, &'static str, Option<String>)> {
    let buildkit_tlsdir = green.env(CARGOGREEN_BUILDKIT_TLSDIR!()).map(ToOwned::to_owned);
    let mut envs = vec![
        // var!(CARGOGREEN, green.env(CARGOGREEN!()).map(ToOwned::to_owned)),
        var!(CARGOGREEN_LOG_PATH, green.env(CARGOGREEN_LOG_PATH!()).map(ToOwned::to_owned)),
        var!(CARGOGREEN_LOG, green.env(CARGOGREEN_LOG!()).map(ToOwned::to_owned)),
        var!(CARGOGREEN_LOG_STYLE, green.env(CARGOGREEN_LOG_STYLE!()).map(ToOwned::to_owned)),
        var!(CARGOGREEN_RUNNER, Some(green.runner.to_string())),
        var!(BUILDX_BUILDER, green.builder.name.as_deref().map(ToOwned::to_owned)),
        var!(CARGOGREEN_BUILDER_IMAGE, green.builder.image.as_deref().map(ToString::to_string)),
        var!(CARGOGREEN_BUILDKIT_TLSDIR, buildkit_tlsdir),
        var!(CARGOGREEN_SYNTAX_IMAGE, Some(green.syntax.to_string())),
        var!(CARGOGREEN_REGISTRY_MIRRORS, csv(&green.registry_mirrors)),
        var!(CARGOGREEN_CACHE_IMAGES, csv_uris(&green.cache.images)),
        var!(CARGOGREEN_CACHE_FROM_IMAGES, csv_uris(&green.cache.from_images)),
        var!(CARGOGREEN_CACHE_TO_IMAGES, csv_uris(&green.cache.to_images)),
        var!(CARGOGREEN_FINAL_PATH, green.r#final.path.as_deref().map(ToString::to_string)),
        var!(CARGOGREEN_BASE_IMAGE, Some(green.base.image.to_string())),
        var!(CARGOGREEN_SET_ENVS, csv(&green.set_envs)),
        var!(CARGOGREEN_PKG_, "expr", None), // Stands for those set, if any
        var!(CARGOGREEN_COMPONENTS, csv(&green.components)),
        var!(CARGOGREEN_ADD_APT, csv(&green.add.apt)),
        var!(CARGOGREEN_ADD_APK, csv(&green.add.apk)),
        var!(CARGOGREEN_EXPERIMENT, csv(&green.experiment)),
        var!(CARGOGREEN_TOML, green.env(CARGOGREEN_TOML!()).map(ToOwned::to_owned)),
    ];
    if !green.computed.pkg_vars.is_empty() {
        let at = envs.iter().position(|(var, ..)| var == CARGOGREEN_PKG_!()).expect("BUG: listed");
        let doc = envdocs!(CARGOGREEN_PKG_, "expr");
        let _ = envs.splice(
            at..=at,
            green.computed.pkg_vars.vars().map(|(var, val)| (var, doc, Some(val))),
        );
    }
    envs
}

fn for_all_or_filtered(
    green: &Green,
    vars: Vec<String>,
    f: impl Fn(bool, &str, &'static str, Option<&str>) -> Result<()>,
) -> Result<()> {
    let mut envs = all_envs(green);
    if vars.is_empty() {
        for (k, doc, v) in envs {
            f(true, &k, doc, v.as_deref())?
        }
        return Ok(());
    }

    envs.retain(|(k, _, _)| vars.contains(k));
    for var in vars {
        let (doc, v) = match envs.iter().find(|(k, _, _)| *k == var) {
            Some((_, doc, v)) => (*doc, v.as_deref()),
            None if var.starts_with(CARGOGREEN_PKG_!()) => {
                (envdocs!(CARGOGREEN_PKG_, "expr"), None)
            }
            None => bail!("Unexpected env {var}"),
        };
        f(false, &var, doc, v)?
    }

    Ok(())
}

impl Green {
    fn envs(&self, vars: Vec<String>) -> Result<()> {
        for_all_or_filtered(
            self,
            vars,
            |all: bool, var: &str, _doc: &'static str, val: Option<&str>| {
                let prefix = if all { format!("{var}=") } else { "".to_owned() };
                let val = safeify(val.unwrap_or_default())?;
                println!("{prefix}{val}");
                Ok(())
            },
        )
    }

    fn docs(&self, vars: Vec<String>) -> Result<()> {
        let color = self.computed.color;
        for_all_or_filtered(
            self,
            vars,
            |_all: bool, var: &str, doc: &'static str, val: Option<&str>| {
                let skin = if color { MadSkin::default() } else { MadSkin::no_style() };
                println!();
                skin.print_text(&format!("# ${var}"));
                if let Some(val) = val {
                    let val = val.trim().lines().collect::<Vec<_>>().join("\n> ");
                    skin.print_text(&format!("> {val}"));
                    println!();
                }
                skin.print_text(doc);
                Ok(())
            },
        )
    }
}
