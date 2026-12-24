use std::{
    env, ffi::OsStr, fs, mem::take, os::unix::fs::OpenOptionsExt, path::PathBuf, process::ExitCode,
    time::Instant,
};

use anyhow::{Result, anyhow, bail};
use tokio::{join, process::Command, runtime::Builder};

use crate::{
    all_our_envs::{
        CARGOGREEN_FINAL_PATH, CARGOGREEN_LOG_PATH, CARGOGREEN_PKG_, CARGOGREEN_PLUGINSETTINGS,
        CARGOGREEN_RUNNER, RUSTC_WRAPPER,
    },
    cargo_green::Startup,
    coloring::Paint,
    dirs::{Dirs, create_current_target_dir, hashed_args, our_dirs, tmp},
    green::{Green, toml_name},
    lockfile::CargoLock,
    logging::setup_logging,
    redact::Vars,
    remote::RemotePool,
    runner::Runner,
    stats::Report,
    sys::ONLY_OURS_MODE,
    workspace::Pointed,
};

#[macro_use]
mod all_our_envs;

mod add;
mod base_image;
mod build;
mod builder;
mod buildkitd;
mod bwrap;
mod cache;
mod cargo_arguments;
mod cargo_green;
mod challenges;
mod checkouts;
mod chitchat;
mod clean;
mod cmd;
mod coloring;
mod containerfile;
mod cratesio;
mod dialect;
mod dirs;
mod doctor;
mod dotd;
mod du;
mod experiments;
mod ext;
mod r#final;
mod green;
mod image_uri;
mod incremental;
mod lockfile;
mod logging;
mod md;
mod nix;
mod on_path;
mod pkg;
mod progress;
mod proxies;
mod rechrome;
mod redact;
mod registry;
mod relative;
mod remote;
mod retrier;
mod runner;
mod runner_limits;
mod rustc_arguments;
mod rustup;
mod stage;
mod stats;
mod supergreen;
mod sys;
mod toml_var;
mod unused;
mod ustar;
mod workspace;
mod wrap;

const PKG: &str = env!("CARGO_PKG_NAME");
const REPO: &str = env!("CARGO_PKG_REPOSITORY");
const VSN: &str = env!("CARGO_PKG_VERSION");

// TODO: make this actually show up in `cargo --list`
cargo_subcommand_metadata::description! {
    "Sandbox & cache cargo builds and execute jobs remotely"
}

fn main() -> ExitCode {
    match actual_main() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            // Only the environment matters here, for colors
            let green = Green { env: env::vars().collect(), ..Default::default() };
            green.fail(&e.to_string());
            ExitCode::FAILURE
        }
    }
}

fn actual_main() -> Result<bool> {
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("Failed to install rustls crypto provider");

    let env: Vars = env::vars().collect();
    let mut args = env::args();

    let arg0 = args.next().expect("$0 has to be set");
    if PathBuf::from(&arg0).file_name() != Some(OsStr::new(PKG)) {
        bail!("This binary should be named `{PKG}`")
    }

    if let Some(wrapper) = env.get(RUSTC_WRAPPER!()) {
        // Now running as a subprocess

        if PathBuf::from(&wrapper).file_name() != Some(OsStr::new(PKG)) {
            bail!("A {RUSTC_WRAPPER} other than `{PKG}` is already set: {wrapper}")
        }

        let Some(green) = env.get(CARGOGREEN_PLUGINSETTINGS!()) else {
            bail!(
                "`{PKG}` is not to be set as {RUSTC_WRAPPER} by hand: it is a cargo plugin.
Unset {RUSTC_WRAPPER}={wrapper:?} then run e.g. `cargo green build` (instead of `cargo build`)"
            )
        };
        let mut green: Green = serde_json::from_str(green)
            .map_err(|e| anyhow!("BUG: {CARGOGREEN_PLUGINSETTINGS} is unreadable: {e}"))?;

        if let Some(weird) = env.get(CARGOGREEN!()) {
            bail!("It's turtles all the way down! ({weird:?})")
        }
        // SAFETY: environment access only happens in single-threaded code.
        unsafe { env::set_var(CARGOGREEN!(), "1") };

        let args: Vec<_> = args.collect();
        green.env = env; // Refresh

        return block_on(async {
            green.paths.hold_lifeline().await;

            // Dance to wrap build script execution: their stand-ins call us back through here.
            // Cargo calls its wrapper with rustc's path then at least one argument: a lone
            // argument is the stand-in's path, which the kernel passes on.
            if let [exe] = &args[..] {
                return wrap::exec_build_script(green, exe.into()).await.map(|()| true);
            }

            wrap::rustc(green, arg0, args, tools::pwd()).await.map(|()| true)
        });
    }

    block_on(really_actual_main(arg0, args, env))
}

fn block_on(f: impl Future<Output = Result<bool>>) -> Result<bool> {
    let rt = Builder::new_multi_thread().enable_all().name(PKG).build()?;
    let done = rt.block_on(f);
    // Not waiting on what's left (eg. upkeep, stuck on some disk): it's all of no use by now
    rt.shutdown_background();
    done
}

async fn really_actual_main(arg0: String, mut args: env::Args, env: Vars) -> Result<bool> {
    let first = args.next();
    if first.as_deref() != Some("green") {
        supergreen::help();
        return Ok(matches!(first.as_deref(), Some("--version" | "-V"))); // Exit zero on version read
    }

    let Some((cargo, toolchain)) = env.get(CARGO!()).zip(env.get(RUSTUP_TOOLCHAIN!()).cloned())
    else {
        bail!("This cargo plugin must be run like `cargo green ...`")
    };

    let arg2 = args.next();

    // https://rust-lang.github.io/rustup/overrides.html#toolchain-override-shorthand
    if let Some(toolchain) = arg2.as_ref().and_then(|arg2| arg2.strip_prefix('+')) {
        // Special handling: call was `cargo green +toolchain ..` (probably from `alias cargo='cargo green'`).
        //  Let's flip this back into `cargo +toolchain green ..`
        let mut cmd = Command::new("cargo");
        cmd.arg(format!("+{toolchain}"));
        cmd.arg("green");
        cmd.args(args);
        cmd.kill_on_drop(true);
        return Ok(cmd.status().await?.success());
    }

    let mut cmd = Command::new(cargo);
    cmd.kill_on_drop(true);
    if let Some(arg2) = arg2 {
        cmd.arg(arg2);
    }
    cmd.args(args);

    let (verbose, color, targets, subcommand) = {
        let cargoargs = cargo_arguments::parse(cmd.as_std().get_args());
        (
            cargoargs.as_ref().map(|a| a.verbose > 0).unwrap_or_default(),
            cargoargs.as_ref().and_then(cargo_arguments::CargoArgs::color),
            cargoargs
                .as_ref()
                .map(|a| a.targets(env.get_nonempty("CARGO_BUILD_TARGET")))
                .unwrap_or_default(),
            cargoargs.and_then(|a| a.subcommand()),
        )
    };

    if let Some(ref subcommand) = subcommand {
        let close = matches!(strsim::damerau_levenshtein("green", subcommand), 0..=2)
            || matches!(strsim::damerau_levenshtein("supergreen", subcommand), 1..=3);
        if close {
            bail!("Did you mean 'supergreen' by typing {subcommand:?}?")
        }
    }

    #[rustfmt::skip]
    let handled = subcommand.as_deref().is_some_and(|arg| {
        // Subcommands that needn't our wrapping: `cargo --list` modulo plugins.
        // (naked) add config fix fmt generate-lockfile help info init
        // locate-project login logout metadata new owner pkgid read-manifest
        // remove report rm search tree uninstall vendor verify-project
        // version yank
            matches!(
                arg,
                "supergreen" | "b" | "bench" | "build" | "c" | "check" |
                "clean" | "clippy" | "d" | "doc" | "fetch" | "install" |
                "package" | "publish" | "r" | "run" | "rustc" | "rustdoc" |
                "t" | "test" | "update"
            )
    });
    let is_install = subcommand.as_deref() == Some("install");

    if !handled {
        return Ok(cmd.status().await?.success());
    }

    // Shortcut here just for `cargo green supergreen --help` to avoid some calculations
    if supergreen::just_help() {
        supergreen::help();
        return Ok(true);
    }

    // TODO: TUI above cargo output (? https://docs.rs/prodash )

    if let Some(log) = env.get(CARGOGREEN_LOG!()) {
        cmd.env(CARGOGREEN_LOG!(), log);
        let path = env.get(CARGOGREEN_LOG_PATH!()).cloned().unwrap_or_else(|| {
            tmp()
                .join(format!("{PKG}-{}.log", hashed_args(&env, cmd.as_std().get_args())))
                .to_string()
        });
        let path = camino::absolute_utf8(path)
            .map_err(|e| anyhow!("Failed canonicalizing {CARGOGREEN_LOG_PATH}: {e}"))?;
        cmd.env(CARGOGREEN_LOG_PATH!(), &path);
        let _ = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .append(true)
            .mode(ONLY_OURS_MODE)
            .open(&path);

        if !log.is_empty() {
            setup_logging(&path, PKG)?;
        }
    }

    assert!(env.get(CARGOGREEN!()).is_none());
    assert!(env.get(CARGOGREEN_PLUGINSETTINGS!()).is_none());

    let Pointed { wroot, manifest, root_manifest } = Pointed::from_args(&tools::pwd(), is_install)?;
    let (manifest, root_manifest) = (&manifest, root_manifest.as_ref());

    let mut runner = Runner::default();
    if let Some(val) = env.get(CARGOGREEN_RUNNER!()) {
        runner = val.parse().map_err(|e| anyhow!("{CARGOGREEN_RUNNER}={val:?} {e}"))?;
    }

    if subcommand.as_deref() == Some("update") {
        runner = Runner::None; // No (yet) need for a runner / remote
    }

    if subcommand.as_deref() == Some("clean") {
        let true = cmd.status().await?.success() else { return Ok(false) };
        let Some(dry_run) = clean::is_dry_run(cmd.as_std().get_args()) else { return Ok(true) };
        return clean::main(env, runner, dry_run).await.map(|()| true);
    }

    let mut dirs = our_dirs()?;
    if runner.is_nix()
        && let Some(dirs) = dirs.as_mut()
    {
        // What Nix links isn't BuildKit's bits (nor is what its C toolchain compiles)
        dirs.results_suffix = Some(".nix".to_owned());
    }
    match dirs.as_ref().map(Dirs::setup) {
        Some(Err(_)) if supergreen::doctoring() => {} // wait til appointment
        Some(Err(e)) => return Err(e),
        _ => {}
    }

    let remote = env.remote_daemon(runner)?;
    let shutdown = RemotePool::maybe_start(remote.as_ref(), runner, dirs.as_ref()).await?;

    let rustup_home = rustup::home()?;
    let toolchain = rustup::pinned(&toolchain, &rustup_home)?; // Eg resolve "stable" to "1.94.1"
    let startup = Startup { toolchain, rustup_home, wroot, verbose, runner, dirs };
    let res = (async {
        let mut green = Green::new_from_env_then_manifests(env, manifest, root_manifest)?;
        let apptmt = cargo_green::main(&mut green, startup, remote.as_ref()).await?;
        if !green.incremental() {
            #[rustfmt::skip]
            let felt_by = matches!(subcommand.as_deref(), Some("b" | "bench" | "build" | "c" | "check" | "clippy" | "r" | "run" | "rustc" | "t" | "test"));
            if felt_by {
                green.warn_about_disabling_incremental(manifest);
            }
            cmd.env(CARGO_INCREMENTAL!(), "0");
        }
        match subcommand.as_deref() {
            Some("supergreen") => {
                supergreen::main(green, remote.as_ref(), apptmt).await.map(|()| true)
            }
            Some("update") => {
                let before = CargoLock::read(&green.paths.wroot).ok(); // Whatever's wrong with the lockfile is for cargo to say
                let true = cmd.status().await?.success() else { return Ok(false) };
                let locked = CargoLock::read(&green.paths.wroot)?; // Re-read
                if let Err(e) = green.check_pkg_exprs(&locked.packages()) {
                    green.warn(&e.to_string()); // Don't fail: just updated
                }
                if locked.has_flaky_changes_since(before.as_ref()) {
                    let _ = cmd.output().await; // Silently reverts the flakes 🤞
                }
                Ok(true)
            }
            Some("fetch") => {
                let true = cmd.status().await?.success() else { return Ok(false) }; // May write Cargo.lock
                let locked = CargoLock::read(&green.paths.wroot)?; // Re-read
                green.check_pkg_exprs(&locked.packages())?;
                green.prebuild(Some(&locked), &targets).await.map(|()| true)
            }
            _ => {
                on_path::check(&green.env)?; // Check before wrapping

                let locked = match (!is_install).then(|| CargoLock::read(&green.paths.wroot)) {
                    Some(Err(e)) if green.has_pkg_settings() => {
                        bail!("Package settings can't be checked without a lockfile: {e}")
                    }
                    locked => locked.and_then(Result::ok),
                };
                if let Some(ref locked) = locked {
                    green.check_pkg_exprs(&locked.packages())?;
                } else if is_install && green.has_pkg_settings() {
                    // TODO: when `cargo install`-ing, we don't have a lockfile (yet). So nothing tells which
                    // packages are to be expected. cc <https://github.com/rust-lang/cargo/issues/9700>
                    green.warn(&format!(
                        "Package settings ({}, {CARGOGREEN_PKG_}*) can't be verified with `cargo green install`",
                        toml_name("pkg"),
                    ));
                }
                let (prebuilt, answers) =
                    join!(green.prebuild(locked.as_ref(), &targets), green.challenge_rustc());
                prebuilt?;
                green.base.answers = answers;

                let target_dir = create_current_target_dir(
                    green.env(CARGO_TARGET_DIR!()),
                    cmd.as_std().get_args(),
                    &green.env,
                    &green.paths.wroot,
                    is_install,
                )?;
                cmd.env(CARGO_TARGET_DIR!(), target_dir.as_str());

                let chitchat = green.paths.new_chitchat();
                green.paths.chitchat_sock = chitchat.as_ref().map(chitchat::Server::sock);
                if chitchat.is_none() && green.r#final.path.is_some() {
                    green.warn(&format!(
                        "{CARGOGREEN_FINAL_PATH} won't be written: wrappers have no socket to tell its parts to"
                    ));
                }
                green.paths.host_target_dir = Some(target_dir);

                cmd.env(RUSTC_WRAPPER!(), arg0);
                cmd.env(CARGOGREEN_PLUGINSETTINGS!(), serde_json::to_string(&green)?);

                let upkeep = green.paths.dirs.as_ref().map(Dirs::upkeep);
                let start = Instant::now();
                let success = cmd.status().await?.success();
                let wall_ms = stats::ms_since(start);
                drop(upkeep); // Done or not

                let mut report = match chitchat {
                    Some(chitchat) => chitchat.shutdown(wall_ms).await,
                    None => Report::default(),
                };
                green.paths.chitchat_sock = None; // Over: we're the one printing warnings now
                report.warnings().for_each(|warning| green.warn(&warning));

                // Even when cargo failed: then the final path builds up to what failed
                green.write_final_path(take(&mut report.finals))?;

                if green.runner.is_buildkit() {
                    green.warn_if_nearly_full().await;
                }

                if !report.is_empty() {
                    let paint = Paint::for_stderr(green.env.color_stderr_flagged(color));
                    eprint!("{}", report.report(&paint));
                }

                Ok(success)
            }
        }
    })
    .await;
    shutdown.await;
    res
}

mod tools {
    use std::env;

    use camino::Utf8PathBuf;

    pub(super) fn pwd() -> Utf8PathBuf {
        env::current_dir()
            .expect("$PWD does not exist or is otherwise unreadable")
            .try_into()
            .expect("$PWD is not utf-8")
    }
}
