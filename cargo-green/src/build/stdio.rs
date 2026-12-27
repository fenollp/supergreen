//! Builds' STDIOs, forwarded to `cargo`

use std::collections::{BTreeSet, VecDeque};

use anyhow::{Result, anyhow};
use indexmap::IndexMap;
use log::{debug, info, warn};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::ChildStderr,
    sync::oneshot::Sender,
};

use super::failures::hide_credentials_on_rate_limit;
use crate::{
    dirs::Paths,
    progress::{self, Progress},
    rechrome,
    stage::Stage,
    sys::cargo,
};

/// Logs the runner's progress, and reads from it how much of the build was already done.
pub(super) async fn build_stderr(
    stderr: ChildStderr,
    mut tx_err: Option<Sender<String>>,
    target: &Stage,
) -> Result<Progress> {
    let mut lines = BufReader::new(stderr).lines();

    // Our own stages (and only them) end with the crate's MdId, as does the target
    let suffix = target.as_str().rsplit_once('-').map_or(target.as_str(), |(_, suffix)| suffix);
    let mut parser = progress::Parser::new(suffix);
    while let Some(line) = lines.next_line().await.transpose() {
        let line = line.map_err(|e| anyhow!("Failed streaming STDERR: {e}"))?;
        let line = strip_ansi_escapes::strip_str(&line);
        let false = line.is_empty() else { continue };
        info!("✖ {line}");

        if let Some((_, rhs)) = line.split_once("ERROR: ")
            && let Some(tx_err) = tx_err.take()
        {
            let _ = tx_err.send(rhs.to_owned());
        }

        parser.feed(&line);
    }
    let progress = parser.finish();
    info!("runner progress: {progress}");
    Ok(progress)
}

/// Keep a ~1MB rolling text buffer of stderr for try_to_help
#[must_use]
pub(super) async fn tee_stderr(stderr: ChildStderr) -> String {
    let mut lines = BufReader::new(stderr).lines();
    let mut ring = VecDeque::new();
    // Ignore errors: we're just toying with logs here
    while let Ok(Some(line)) = lines.next_line().await {
        ring.extend(line.as_bytes());
        ring.push_back(b'\n');
        const CAP: usize = 1 << 20; // 1 MiB
        while ring.len() > CAP {
            ring.pop_front();
        }
    }
    String::from_utf8_lossy(ring.make_contiguous()).into_owned()
}

impl Paths {
    pub(crate) fn fwd_stderr_to_cargo(&self, line: &str) {
        cargo().stderr(&self.un_rewrite_str(line));
    }

    pub(crate) fn fwd_stdout_to_cargo(&self, line: &str) {
        cargo().stdout(&self.un_rewrite_str(line));
    }

    /// Whether `path` names a file of the image only, that maps to no host path
    /// (e.g. `/usr/share/wayland-protocols/...`, unlike `/usr/local/cargo/...`).
    #[must_use]
    fn only_in_image(&self, path: &str) -> bool {
        path.starts_with('/') && self.un_rewrite_str(path) == path
    }
}

#[derive(Debug, Default)]
pub(super) struct FromStderr {
    pub(super) stderr: Vec<String>,
    /// BTreeSet, not IndexSet: the order means nothing
    pub(super) envs: BTreeSet<String>,
    /// BTreeSet, not IndexSet: the order means nothing
    pub(super) libs: BTreeSet<String>,
}

impl Paths {
    #[must_use]
    pub(super) fn fwd_stderr(&self, stderr: &str, badge: Option<&'static str>) -> FromStderr {
        let mut acc = FromStderr::default();
        // Lines as they were, blank ones too: cargo keeps them (in `output` and `stderr` files)
        for line in stderr.lines() {
            if let Some(badge) = badge {
                debug!("{badge} {}", strip_ansi_escapes::strip_str(line));
                let mut msg = line.to_owned();

                if let Some(var) = rechrome::env_not_comptime_defined(&msg) {
                    acc.envs.insert(var.to_owned());
                    if let Some(new_msg) = rechrome::suggest_set_envs(var, &msg) {
                        info!("suggesting to passthrough missing env with set-envs {var:?}");
                        msg = new_msg;
                    }
                }

                if let Some(lib) = rechrome::lib_not_found(&msg) {
                    acc.libs.insert(lib.to_owned());
                    if let Some(new_msg) = rechrome::suggest_add(lib, &msg) {
                        info!("suggesting to add lib to base image {lib:?}");
                        msg = new_msg;
                    }
                }

                hide_credentials_on_rate_limit(&mut msg);

                acc.stderr.push(msg.clone());
            } else {
                self.fwd_stderr_to_cargo(line);
            }
        }
        acc
    }
}

#[derive(Debug, Default)]
pub(super) struct FromStdout {
    pub(super) stdout: Vec<String>,
    /// An IndexMap, not a BTreeMap: these stay in the order build scripts printed them. A variable
    /// printed many times, with differing values, keeps its first place and its last value.
    pub(super) rustc_envs: IndexMap<String, String>,
}

impl Paths {
    #[must_use]
    pub(super) fn fwd_stdout(&self, stdout: &str, badge: Option<&'static str>) -> FromStdout {
        let mut acc = FromStdout::default();
        // Lines as they were, blank ones too: cargo keeps them, and only reads directives that start
        // lines (`  cargo::warning=` is no warning)
        for line in stdout.lines() {
            if let Some(badge) = badge {
                debug!("{badge} {}", strip_ansi_escapes::strip_str(line));
            }

            let modern = line.strip_prefix("cargo::");
            if let Some(rhs) = modern.or_else(|| line.strip_prefix("cargo:")) {
                // https://doc.rust-lang.org/cargo/reference/build-scripts.html#outputs-of-the-build-script
                // > MSRV: 1.77 is required for cargo::KEY=VALUE syntax. To support older versions, use the cargo:KEY=VALUE syntax.
                if let Some(path) = rhs.strip_prefix("rerun-if-changed=") {
                    // PATH — Tells Cargo when to re-run the script.
                    // Cargo looks for it on the host: one only in the image, it would never
                    // find, and so rerun that build script every time. Changes to such files
                    // come with the base image, which is part of the recipe already.
                    if self.only_in_image(path) {
                        info!("not passing on {line:?}: that file is only in the image");
                        continue;
                    }
                } else if rhs.starts_with("rerun-if-env-changed=") {
                    // VAR — Tells Cargo when to re-run the script.
                } else if rhs.starts_with("rustc-link-arg=") {
                    // FLAG — Passes custom flags to a linker for benchmarks, binaries, cdylib crates, examples, and tests.
                } else if rhs.starts_with("rustc-link-arg-cdylib=") {
                    // FLAG — Passes custom flags to a linker for cdylib crates.
                } else if rhs.starts_with("rustc-link-arg-bin=BIN=") {
                    // FLAG — Passes custom flags to a linker for the binary BIN.
                } else if rhs.starts_with("rustc-link-arg-bins=") {
                    // FLAG — Passes custom flags to a linker for binaries.
                } else if rhs.starts_with("rustc-link-arg-tests=") {
                    // FLAG — Passes custom flags to a linker for tests.
                } else if rhs.starts_with("rustc-link-arg-examples=") {
                    // FLAG — Passes custom flags to a linker for examples.
                } else if rhs.starts_with("rustc-link-arg-benches=") {
                    // FLAG — Passes custom flags to a linker for benchmarks.
                } else if rhs.starts_with("rustc-link-lib=") {
                    // LIB — Adds a library to link.
                } else if rhs.starts_with("rustc-link-search=") {
                    // [KIND=]PATH — Adds to the library search path.
                } else if rhs.starts_with("rustc-flags=") {
                    // FLAGS — Passes certain flags to the compiler.
                } else if rhs.starts_with("rustc-cfg=") {
                    // KEY[="VALUE"] — Enables compile-time cfg settings.
                } else if rhs.starts_with("rustc-check-cfg=") {
                    // CHECK_CFG – Register custom cfgs as expected for compile-time checking of configs.
                } else if rhs.starts_with("rustc-env=") {
                    // VAR=VALUE — Sets an environment variable.
                    if let Some((var, val)) = rhs.trim_start_matches("rustc-env=").split_once("=") {
                        // NOTE: cargo errors if second '=' doesn't exist
                        acc.rustc_envs.insert(var.to_owned(), val.to_owned());
                    }
                } else if modern.is_some() && rhs.starts_with("error=") {
                    // MESSAGE — Displays an error on the terminal.
                    // No new keys to the old syntax: `cargo:error=` is metadata (below).
                } else if rhs.starts_with("warning=") {
                    // MESSAGE — Displays a warning on the terminal.
                } else if rhs.starts_with("metadata=") {
                    // KEY=VALUE — Metadata, used by links scripts.
                } else if modern.is_none() {
                    // rhs contains the ≤1.77 way of passing metadata:
                    // KEY=VALUE — Metadata, used by links scripts.
                    //   https://doc.rust-lang.org/cargo/reference/build-scripts.html#the-links-manifest-key
                    // e.g: crate zstd-sys prints cargo:include=/some/path
                    //   which cargo actually interprets as cargo::metadata=include=/some/path
                    //     which then sets env DEP_ZSTD_INCLUDE=/some/path
                } else if badge.is_some() {
                    warn!("unexpected cargo directive {rhs:?}")
                }
            }

            if badge.is_some() {
                acc.stdout.push(line.to_owned());
            } else {
                self.fwd_stdout_to_cargo(line);
            }
        }
        acc
    }
}

#[cfg(test)]
mod pass_the_salt {
    use super::FromStdout;
    use crate::dirs::Paths;

    /// A build script's `rustc-env` sets an env var for its crate, with either syntax:
    /// `cargo::` (Rust 1.77+) or `cargo:`. Only at the start of a line.
    #[test]
    fn rustc_env_instructions_set_env_vars_at_line_start() {
        for prefix in ["cargo:", "cargo::"] {
            let set = Paths::default().fwd_stdout(&format!("{prefix}rustc-env=A=b c"), Some("➤"));
            let set: Vec<_> = set.rustc_envs.into_iter().collect();
            assert_eq!(set, [("A".to_owned(), "b c".to_owned())], "{prefix}");
            let echoed =
                Paths::default().fwd_stdout(&format!("echo {prefix}rustc-env=A=b"), Some("➤"));
            assert!(echoed.rustc_envs.is_empty(), "{prefix}");
        }
    }

    /// Cargo never gets to watch files only the image has, only files the host has too.
    #[test]
    fn rerun_if_changed_only_on_host_paths() {
        let paths = Paths {
            cargo_home: "/h/.cargo".into(),
            wroot: "/h/work".into(),
            host_target_dir: Some("/h/target".into()),
            ..Default::default()
        };
        for prefix in ["cargo:", "cargo::"] {
            for (line, kept) in [
                ("rerun-if-changed=//usr/share/wayland-protocols/a.xml", false),
                ("rerun-if-changed=/usr/include/b.h", false),
                ("rerun-if-changed=src/c.c", true),
                ("rerun-if-changed=/cargo-green/d.c", true),
                ("rerun-if-changed=/target/release/build/e/out/f", true),
                ("rerun-if-changed=/usr/local/cargo/git/checkouts/g", true),
                ("rustc-link-search=/usr/lib", true),
            ] {
                let line = format!("{prefix}{line}");
                let FromStdout { stdout, .. } = paths.fwd_stdout(&line, Some("➤"));
                assert_eq!(stdout == [line.clone()], kept, "{line}");
            }
        }
    }

    #[test]
    fn un_rewrites_target_dir_before_outputting_to_cargo() {
        let paths = Paths { host_target_dir: Some("/some/path".into()), ..Default::default() };

        let msg = r#"
        {"$message_type":"artifact","artifact":"/target/release/deps/libclap_derive-fcea659dae5440c4.so","emit":"link"}
        {"$message_type":"diagnostic","message":"2 warnings emitted","code":null,"level":"warning","spans":[],"children":[],"rendered":"warning: 2 warnings emitted\n\n"}
        hi!
        "#;
        assert_eq!(
            paths.un_rewrite_target_dir_str(msg),
            r#"
        {"$message_type":"artifact","artifact":"/some/path/release/deps/libclap_derive-fcea659dae5440c4.so","emit":"link"}
        {"$message_type":"diagnostic","message":"2 warnings emitted","code":null,"level":"warning","spans":[],"children":[],"rendered":"warning: 2 warnings emitted\n\n"}
        hi!
        "#
        );
    }
}
