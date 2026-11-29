use anyhow::{Result, anyhow, bail};
use camino::Utf8PathBuf;
use tokio::process::Command;

use crate::{
    all_our_envs::{CARGO_MANIFEST_DIR, CARGO_PKG_NAME, CARGO_PKG_VERSION, RUSTC_WRAPPER},
    green::Green,
    rustc_arguments::expand_argfiles,
};

#[cfg(test)]
pub(crate) mod tree;

mod build_script;
mod envs;
mod mds;
pub(crate) use mds::in_result;
mod rustc;

pub(crate) use build_script::exec_build_script;
#[cfg(test)]
pub(crate) use envs::fmap_env;
pub(crate) use envs::{pass_env, safeify};
pub(crate) use rustc::wrap_rustc;

// NOTE: this RUSTC_WRAPPER program only ever gets called by `cargo`, so we save
//       ourselves some trouble and assume std::path::{Path, PathBuf} are UTF-8.

pub(crate) async fn rustc(
    green: Green,
    arg0: String,
    args: Vec<String>,
    pwd: Utf8PathBuf,
) -> Result<()> {
    let args = expand_argfiles(&pwd, args)?;
    let argz: Vec<&str> = args.iter().take(3).map(AsRef::as_ref).collect();

    let argv = |times| args.iter().skip(times).cloned().collect();
    let is_rustc = |bin: &str| bin.ends_with("rustc");
    // Build scripts' probes (e.g. autocfg's) compile code they pipe in, through $RUSTC_WRAPPER
    // when they run here (with no runner): rustc then runs as is.
    let reads_stdin = args.iter().any(|arg| arg == "-");

    match argz.as_slice() {
        [rustc, args @ ..] if is_rustc(rustc) && compiles(args) && !reads_stdin => {
            wrap_rustc(green, argv(1), &pwd, call_rustc(rustc, argv(1))).await
        }
        [driver, rustc, arg, ..]
            if is_rustc(rustc) && (*arg == "-" || is_edition(arg) || compiles(&[arg])) =>
        {
            // TODO: wrap driver? + rustc
            // driver: e.g. $RUSTUP_HOME/toolchains/stable-x86_64-unknown-linux-gnu/bin/clippy-driver
            // cf. https://github.com/rust-lang/rust-clippy/tree/da27c979e29e78362b7a2a91ebcf605cb01da94c#using-clippy-driver
            call_rustc(driver, argv(2)).await
        }
        [_driver, rustc, ..] if is_rustc(rustc) => call_rustc(rustc, argv(2)).await,
        [rustc, ..] if is_rustc(rustc) => call_rustc(rustc, argv(1)).await,
        _ => bail!(
            "BUG: {RUSTC_WRAPPER}={arg0}'s input unexpected:\n\targs = {args:?}\n\tenvs = {vars:?}\n",
            vars = green.env,
        ),
    }
}

#[must_use]
fn is_edition(arg: &str) -> bool {
    arg.starts_with("--edition=")
}

/// Whether cargo's call to rustc, given its first arguments, is about compiling a crate
#[must_use]
fn compiles(args: &[&str]) -> bool {
    match args {
        ["--crate-name", ..] => true,
        [edition, "--crate-name", ..] => is_edition(edition), // Old cargos (eg. 1.33)
        _ => false,
    }
}

#[test]
fn what_compiles() {
    assert!(compiles(&["--crate-name", "fd"]));
    assert!(compiles(&["--edition=2018", "--crate-name"]));
    assert!(!compiles(&["-", "--crate-name"]));
    assert!(!compiles(&["-vV"]));
}

#[test]
fn passthrough_getting_rust_target_specific_information() {
    #[rustfmt::skip]
    let first_few_args = &[
        "$PWD/rustcbuildx/rustcbuildx",
        "$HOME/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin/rustc",
        "-",
        "--crate-name", "___",
        "--print=file-names",
        "--crate-type", "bin",
        "--crate-type", "rlib",
        "--crate-type", "dylib",
        "--crate-type", "cdylib",
        "--crate-type", "staticlib",
        "--crate-type", "proc-macro",
        "--print=sysroot",
        "--print=split-debuginfo",
        "--print=crate-name",
        "--print=cfg",
    ]
    .into_iter()
    .take(4)
    .map(ToOwned::to_owned)
    .collect::<Vec<String>>();

    let first_few_args =
        first_few_args.iter().skip(1).take(3).map(String::as_str).collect::<Vec<_>>();
    assert_eq!(
        match &first_few_args[..] {
            [_rustc, "-", ..] | [_rustc, _ /*driver*/, "-", ..] => 1,
            [_rustc, "--crate-name", _crate_name, ..] => 2,
            _ => 3,
        },
        1
    );
}

/// NOTE: not running inside Docker: local install SHOULD match Docker image setup
/// Meaning: it's up to the user to craft their desired $CARGOGREEN_BASE_IMAGE
async fn call_rustc(rustc: &str, args: Vec<String>) -> Result<()> {
    let mut cmd = Command::new(rustc);
    let cmd = cmd.kill_on_drop(true).args(&args);
    let status = cmd
        .spawn()
        .map_err(|e| anyhow!("Failed to spawn {rustc} {args:?}: {e}"))?
        .wait()
        .await
        .map_err(|e| anyhow!("Failed to wait on {rustc} {args:?}: {e}"))?;
    if !status.success() {
        bail!("Failed in {rustc} {args:?}")
    }
    Ok(())
}

pub(crate) struct CrateData {
    /// Unset when executing buildrs, and when building with old cargos (eg. 1.33)
    crate_name: Option<String>,
    pkg_name: String,
    pub(crate) pkg_version: String,
    pkg_manifest_dir: Utf8PathBuf,
}

impl Green {
    /// Envs set by `cargo` about the current crate or the build script being run.
    pub(crate) fn cargo_env(&self) -> CrateData {
        let env = |name| self.env(name).map(ToOwned::to_owned);
        CrateData {
            crate_name: env(CARGO_CRATE_NAME!()),
            pkg_name: env(CARGO_PKG_NAME!()).expect(CARGO_PKG_NAME),
            pkg_version: env(CARGO_PKG_VERSION!()).expect(CARGO_PKG_VERSION),
            pkg_manifest_dir: env(CARGO_MANIFEST_DIR!()).expect(CARGO_MANIFEST_DIR).into(),
        }
    }
}
