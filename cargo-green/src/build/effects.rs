//! What builds did: outputs, STDIOs, and help when they failed

use anyhow::{Error, anyhow};
use camino::Utf8PathBuf;
use indexmap::IndexMap;
use log::info;

use super::{
    failures::{broken_packages, transient},
    stdio::{FromStderr, FromStdout},
};
use crate::{PKG, dirs::Paths, green::Green, progress::Progress};

/// The file paths `rustc` said it emitted to `cargo`, the STDIOs
/// and the `cargo::rustc-env=` lines a build script printed
#[derive(Debug, Default)]
pub(crate) struct Effects {
    pub(crate) written: Vec<Utf8PathBuf>,
    pub(crate) stdout: Vec<String>,
    pub(crate) stderr: Vec<String>,
    /// An IndexMap, not a BTreeMap: these stay in the order build scripts printed them. A variable
    /// printed many times, with differing values, keeps its first place and its last value.
    pub(crate) rustc_envs: IndexMap<String, String>,
    /// What the runner said of the build's progress
    pub(crate) progress: Progress,
}

impl Effects {
    #[must_use]
    pub(crate) fn from_stdio(
        paths: &Paths,
        out: &str,
        err: &str,
        written: Vec<Utf8PathBuf>,
    ) -> Self {
        let FromStdout { stdout, rustc_envs } = paths.fwd_stdout(out, Some("➤"));
        info!("Buildscript {PKG}-specific config: envs:{}", rustc_envs.len());
        let FromStderr { stderr, envs, libs } = paths.fwd_stderr(err, Some("✖"));
        info!("Suggested {PKG}-specific config: envs:{} libs:{}", envs.len(), libs.len());
        Self { stdout, stderr, rustc_envs, written, progress: Progress::default() }
    }

    #[must_use]
    pub(super) fn try_to_help(&self, green: &Green) -> (bool, Error) {
        let rewrite = |it: &mut dyn Iterator<Item = &str>| {
            it.map(|x| green.paths.un_rewrite_str(x)).collect::<Vec<_>>().join("\n")
        };

        // A build script's lines starting with `cargo::{key}`, or with `cargo:{key}` (as before 1.77)
        // when that's one of the old syntax's keys
        let cargo_msgs = |key, old_syntax: bool| {
            rewrite(&mut self.stdout.iter().filter_map(|line| {
                line.strip_prefix("cargo::")
                    .or_else(|| old_syntax.then_some(line).and_then(|l| l.strip_prefix("cargo:")))?
                    .strip_prefix(key)
            }))
        };

        // https://doc.rust-lang.org/cargo/reference/build-scripts.html#cargo-warning
        let cargo_warnings = cargo_msgs("warning=", true);
        // https://doc.rust-lang.org/cargo/reference/build-scripts.html#cargo-error
        // NOTE: in the old syntax `cargo:error=` is metadata
        let cargo_errors = cargo_msgs("error=", false);
        if !cargo_warnings.is_empty() || !cargo_errors.is_empty() {
            let e = anyhow!("Runner failed.\n{cargo_warnings}\n{cargo_errors}\n");
            return (false, e);
        }

        if self.stderr.iter().any(|line| line.contains("you have held broken packages")) {
            let pkgs = broken_packages(self.stderr.iter().map(AsRef::as_ref));
            if !pkgs.is_empty() {
                let e = anyhow!("Unable to install these system packages: {pkgs:?}");
                return (false, e);
            }
        }

        if let Some(e) = transient(self.stderr.iter().map(AsRef::as_ref)) {
            return (true, e);
        }

        let logs = green
            .env(CARGOGREEN_LOG_PATH!())
            .map(|val| format!("\nCheck logs at {val}"))
            .unwrap_or_default();
        let runner = green.runner;
        let infos = if runner.is_nix() {
            "* nix-build --version\n* nix config show".to_owned()
        } else if runner.is_bwrap() {
            "* bwrap --version\n* uname -a".to_owned()
        } else if runner.is_buildctl() {
            "* buildctl --version\n* buildctl debug info\n* buildctl debug workers".to_owned()
        } else {
            format!("* {runner} buildx version\n* {runner} info\n* {runner} buildx ls")
        };
        let e = anyhow!(
            "Runner failed.{logs}\n{stdout}\n{stderr}\n
Please report an issue along with information from the following:
{infos}
* cargo green supergreen env
",
            stdout = rewrite(&mut self.stdout.iter().map(String::as_str)),
            stderr = rewrite(&mut self.stderr.iter().map(String::as_str)),
        );
        (false, e)
    }
}

#[cfg(test)]
mod the_morning_after {
    use super::Effects;
    use crate::{dirs::Paths, green::Green};

    #[test]
    fn stdio_passthrough_from_runner() {
        let lines = [
            r#"{"$message_type":"artifact","artifact":"/tmp/clis-vixargs_0-1-0/release/deps/libclap_derive-fcea659dae5440c4.so","emit":"link"}"#,
            "#47 1.714 hi!",
            "42",
            "error[E0407]: method `backtrace` is not a member of trait `Error`",
            "  --> src/probe.rs:19:9",
            "   |",
            "",
            " \t",
            "  cargo::warning=indented, so no directive",
        ];
        let text = lines.join("\n") + "\n";
        let Effects { stdout, stderr, .. } =
            Effects::from_stdio(&Paths::default(), &text, &text, vec![]);
        assert_eq!(stdout, lines);
        assert_eq!(stderr, lines);
    }

    #[test]
    fn cargo_directives_start_lines() {
        let stdout = [
            "cargo::warning=modern",
            "cargo:warning=legacy",
            "echo cargo:warning=not-one",
            "cargo::warning=both cargo:warning=",
            "cargo::error=bad",
            "cargo:error=metadata",
        ];
        let effects = Effects { stdout: stdout.map(str::to_owned).to_vec(), ..Default::default() };
        let (retry, e) = effects.try_to_help(&Green::default());
        assert!(!retry);
        assert_eq!(e.to_string(), "Runner failed.\nmodern\nlegacy\nboth cargo:warning=\nbad\n");
    }
}

#[cfg(test)]
mod try_to_help {
    use super::Effects;
    use crate::{dirs::Paths, green::Green, runner::Runner};

    fn verdict(stdout: &[&str], stderr: &[&str]) -> (bool, String) {
        verdict_of(Runner::default(), stdout, stderr)
    }

    fn verdict_of(runner: Runner, stdout: &[&str], stderr: &[&str]) -> (bool, String) {
        let green = Green {
            runner,
            env: [("CARGOGREEN_LOG_PATH", "/tmp/log.txt")].into(),
            paths: Paths {
                host_target_dir: Some("/home/u/mycrate/target".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let effects = Effects {
            stdout: stdout.iter().map(|&l| l.to_owned()).collect(),
            stderr: stderr.iter().map(|&l| l.to_owned()).collect(),
            ..Default::default()
        };
        let (retry, e) = effects.try_to_help(&green);
        (retry, e.to_string())
    }

    #[test]
    fn build_script_messages_are_the_error() {
        let (retry, e) = verdict(
            &[
                "cargo:warning=at /target/debug/build/x/out",
                "cargo::error=no compiler",
                "cargo:rustc-cfg=x",
            ],
            &["noise"],
        );
        assert!(!retry);
        assert_snapshots_eq!(
            e,
            snapbox::str![[r#"
Runner failed.
at /home/u/mycrate/target/debug/build/x/out
no compiler

"#]]
        );
    }

    #[test]
    fn packages_that_cannot_be_installed() {
        let stderr = [
            " #1 4.3 You might want to run 'apt --fix-broken install' to correct these.",
            " #1 4.3 E: Unable to correct problems, you have held broken packages.",
            " #1 4.3  libfoo-dev : Depends: libbar1 but it is not installable",
        ];
        let (retry, e) = verdict(&[], &stderr);
        assert!(!retry);
        assert_snapshots_eq!(
            e,
            snapbox::str![[r#"Unable to install these system packages: {"libbar1"}"#]]
        );
    }

    #[test]
    fn transient_failures_are_retried() {
        for stderr in [
            "#5 ERROR: failed to fetch remote https://static.crates.io/x.crate",
            "#5 0.1 read: connection reset by peer",
            "ERROR: error reading from server: EOF",
            "#5 http2: received prior goaway: code: NO_ERROR",
            "error: unknown: failed to copy: httpReadSeeker: failed open: unexpected status from GET request to https://registry-1.docker.io/v2/moby/buildkit/manifests/sha256:8733a13224e377fe2559853a728b8fe73f07aa810a159bfd8120b0e83750c483: 502 Bad Gateway",
            "#3 ERROR: unexpected status from HEAD request to https://x/v2/a/manifests/b: 429 Too Many Requests",
        ] {
            assert!(verdict(&[], &[stderr]).0, "{stderr}");
        }
        assert!(!verdict(&[], &["error[E0425]: cannot find value `x`"]).0);
        // Not found is no hiccup
        let missing =
            "unexpected status from GET request to https://x/v2/a/manifests/b: 404 Not Found";
        assert!(!verdict(&[], &[missing]).0);
    }

    #[test]
    fn reports_ask_for_what_the_runner_has() {
        let (_, e) = verdict_of(Runner::Buildkit, &[], &["x"]);
        assert!(e.contains("* buildctl debug workers\n"), "{e}");
        assert!(!e.contains("buildx"), "{e}");
    }

    #[test]
    fn anything_else_asks_for_a_report() {
        let (retry, e) = verdict(&["out /target/debug/x"], &["err /target/debug/y"]);
        assert!(!retry);
        assert_snapshots_eq!(
            e,
            snapbox::str![[r#"
Runner failed.
Check logs at /tmp/log.txt
out /home/u/mycrate/target/debug/x
err /home/u/mycrate/target/debug/y

Please report an issue along with information from the following:
* docker buildx version
* docker info
* docker buildx ls
* cargo green supergreen env

"#]]
        );
    }
}
