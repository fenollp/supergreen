use std::collections::BTreeSet;

use anyhow::{Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use log::info;
use serde::{Deserialize, Serialize};

use crate::{
    green::Green,
    md::{BuildContext, DIESES, Md},
    sys::fs,
};

#[derive(Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub(crate) struct Final {
    #[doc = envdocs!(CARGOGREEN_FINAL_PATH)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "final-path")]
    pub(crate) path: Option<Utf8PathBuf>,
}

impl Final {
    pub(crate) fn path_from_env(path: &str, var: &str) -> Result<Utf8PathBuf> {
        if path.is_empty() {
            bail!("{var} is empty")
        }
        if path == "-" {
            bail!("{var} must not be {path:?}")
        }
        let path =
            camino::absolute_utf8(path).map_err(|e| anyhow!("Failed canonicalizing {var}: {e}"))?;
        if let Some(dir) = path.parent()
            && !fs().is_dir(dir)
        {
            bail!("{var}={path} is not in an existing directory")
        }
        let probed = if fs().exists(&path) {
            fs().append(&path, "")
        } else {
            fs().write(&path, "").and_then(|()| fs().remove_file(&path))
        };
        if let Err(e) = probed {
            bail!("{var}={path} is not writable: {e}")
        }
        Ok(path)
    }
}

#[must_use]
fn strip_comments(doc: &str) -> String {
    let mut buf = String::new();
    for line in doc.lines() {
        if !line.starts_with(DIESES) {
            buf.push_str(line);
            buf.push('\n');
        }
    }
    buf
}

#[must_use]
fn render_reproducer(contexts: &BTreeSet<BuildContext>, call: &str, envs: &str) -> String {
    let mut buf = String::new();
    buf.push('\n');
    buf.push_str("# Pipe this file to");
    if !contexts.is_empty() {
        //TODO: or additional-build-arguments
        buf.push_str(" (not portable due to usage of local build contexts)");
    }
    buf.push_str(&format!(":\n# {envs} \\\n"));
    buf.push_str(&format!("#   {call} <THIS_FILE\n"));
    buf
}

/// Ends a final path whose Containerfile the builder rejects: see [`crate::md::Compacted`].
const TOO_BIG: &str = "# Not portable: too big for the builder (BuildKit's 16 MiB limits) as is. \
Only buildable compacted, along with results cached on the host that wrote this.";

#[must_use]
fn render_trailing_stage(md: Option<&str>, final_stage: &str, too_big: bool) -> String {
    let mut buf = String::new();
    if let Some(md) = md {
        buf.push('\n');
        for line in md.lines() {
            Md::comment_pretty(line, &mut buf);
        }
    }
    buf.push('\n');
    buf.push_str(final_stage);
    if too_big {
        buf.push('\n');
        buf.push_str(TOO_BIG);
        buf.push('\n');
    }
    buf
}

impl Green {
    #[must_use]
    pub(crate) fn is_primary(&self) -> bool {
        self.env(CARGO_PRIMARY_PACKAGE!()).map(|x| x == "1").unwrap_or_default()
    }

    // NOTE: using $CARGO_PRIMARY_PACKAGE still makes >1 hits in rustc calls history: lib + bin, at least.
    #[must_use]
    fn should_write_final_path(&self) -> Option<&Utf8Path> {
        if let Some(path) = self.r#final.path.as_deref()
            && (self.finalpathnonprimary() || self.is_primary())
        {
            return Some(path);
        }
        None
    }

    pub(crate) fn maybe_write_final_path(
        &self,
        containerfile: &Utf8Path,
        contexts: &BTreeSet<BuildContext>,
        call: &str,
        envs: &str,
    ) -> Result<()> {
        let Some(path) = self.should_write_final_path() else { return Ok(()) };

        info!("reading (RO) containerfile {containerfile}");
        if self.finalpathcomments() {
            fs().copy(containerfile, path)?;
            info!("writing (AW) final path {path}");
        } else {
            let whole = fs()
                .read_to_string(containerfile)
                .map_err(|e| anyhow!("Failed opening (RO) {containerfile}: {e}"))?;
            info!("writing (TW) final path {path}");
            fs().write(path, &strip_comments(&whole))?;
        }

        let call = call.replace(self.paths.wroot.as_str(), "$PWD");
        fs().append(path, &render_reproducer(contexts, &call, envs))?;
        Ok(())
    }

    pub(crate) fn maybe_append_to_final_path(
        &self,
        md_path: &Utf8Path,
        final_stage: String,
        too_big: bool,
    ) -> Result<()> {
        let Some(path) = self.should_write_final_path() else { return Ok(()) };
        info!("appending (AW) to final path {path}");

        let md = self
            .finalpathcomments()
            .then(|| {
                fs().read_to_string(md_path)
                    .map_err(|e| anyhow!("Failed opening (RO) {md_path}: {e}"))
            })
            .transpose()?;

        let trailing = render_trailing_stage(md.as_deref(), &final_stage, too_big);
        fs().append(path, &trailing)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use snapbox::assert_data_eq;

    use super::{Final, Green};
    use crate::{
        dirs::Paths,
        md::BuildContext,
        stage::Stage,
        sys::{Fs, Sys, fake::FakeFs},
    };

    macro_rules! WROOT {
        ($path:literal) => {
            concat!("/home/u/wrk", $path)
        };
    }

    const CONTAINERFILE: &str = WROOT!("/target/debug/crate-0123456789abcdef.Dockerfile");
    const MD: &str = WROOT!("/target/debug/0123456789abcdef.toml");
    const FINAL: &str = WROOT!("/recipe.Dockerfile");

    fn green(experiments: &[&str]) -> Green {
        Green {
            r#final: Final { path: Some(FINAL.into()) },
            experiment: ["finalpathnonprimary"]
                .into_iter()
                .chain(experiments.iter().copied())
                .map(ToOwned::to_owned)
                .collect(),
            paths: Paths { wroot: WROOT!("").into(), ..Default::default() },
            ..Default::default()
        }
    }

    fn with(green: Green, f: impl AsyncFnOnce(Green, Arc<FakeFs>) -> ()) {
        /// A crate's Containerfile with [`crate::md::DIESES`]
        const GENERATED: &str = "\
FROM rust AS rust-9ef82522f11b51bd
##
## this = \"0123456789abcdef\"
##
FROM rust-9ef82522f11b51bd AS dep-N-crate
RUN rustc --crate-name crate src/lib.rs
";
        let fs = FakeFs::new();
        fs.file(CONTAINERFILE, GENERATED);
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(f(green, fs));
    }

    /// Checked early: its dir must exist, nothing left behind, an existing one untouched.
    #[test]
    fn a_final_path_is_checked_writable() {
        let fs = FakeFs::new();
        fs.file("/old/recipe.Dockerfile", "FROM old\n");
        fs.readonly("/ro");
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });

        fs.mkdir("/new");
        let path = Final::path_from_env("/new/recipe.Dockerfile", "$var").unwrap();
        assert_eq!(path, "/new/recipe.Dockerfile");
        assert_eq!(fs.read(&path), None);

        let err = Final::path_from_env("/nope/recipe.Dockerfile", "$var").unwrap_err().to_string();
        assert!(err.contains("$var=/nope/recipe.Dockerfile is not in an existing directory"));
        assert!(!fs.is_dir("/nope".into()));

        let path = Final::path_from_env("/old/recipe.Dockerfile", "$var").unwrap();
        assert_eq!(fs.read(&path).unwrap(), "FROM old\n");

        let err = Final::path_from_env("/ro/recipe.Dockerfile", "$var").unwrap_err().to_string();
        assert!(err.contains("$var=/ro/recipe.Dockerfile is not writable"));
        for path in ["", "-"] {
            assert!(Final::path_from_env(path, "$var").is_err(), "{path:?}");
        }
    }

    #[test]
    fn without_a_final_path_nothing_is_written() {
        with(Green::default(), async |green, fs| {
            green
                .maybe_write_final_path(CONTAINERFILE.into(), &[].into(), "docker build .", "")
                .unwrap();
            green.maybe_append_to_final_path(MD.into(), "".into(), false).unwrap();

            assert_eq!(fs.written(), [CONTAINERFILE]);
            assert_eq!(fs.read(FINAL), None);
        });
    }

    #[test]
    fn the_md_dump_is_dropped_unless_asked_for() {
        with(green(&[]), async |green, fs| {
            green
                .maybe_write_final_path(CONTAINERFILE.into(), &[].into(), "docker build .", "FOO=1")
                .unwrap();

            assert_eq!(fs.written(), [FINAL, CONTAINERFILE]);
            assert_snapshots_eq!(
                fs.read(FINAL).unwrap(),
                snapbox::str![[r#"
FROM rust AS rust-9ef82522f11b51bd
FROM rust-9ef82522f11b51bd AS dep-N-crate
RUN rustc --crate-name crate src/lib.rs

# Pipe this file to:
# FOO=1 \
#   docker build . <THIS_FILE

"#]]
            );
        });
    }

    #[test]
    fn finalpathcomments_keeps_the_md_dump() {
        with(green(&["finalpathcomments"]), async |green, fs| {
            green
                .maybe_write_final_path(CONTAINERFILE.into(), &[].into(), "docker build .", "FOO=1")
                .unwrap();

            assert_eq!(fs.written(), [FINAL, CONTAINERFILE]);
            assert_snapshots_eq!(
                fs.read(FINAL).unwrap(),
                snapbox::str![[r#"
FROM rust AS rust-9ef82522f11b51bd
##
## this = "0123456789abcdef"
##
FROM rust-9ef82522f11b51bd AS dep-N-crate
RUN rustc --crate-name crate src/lib.rs

# Pipe this file to:
# FOO=1 \
#   docker build . <THIS_FILE

"#]]
            );
        });
    }

    #[test]
    fn local_build_contexts_make_the_recipe_unportable() {
        with(green(&[]), async |green, fs| {
            let ctxs = [BuildContext { name: Stage::new("krtsrc"), uri: WROOT!("").into() }];
            green
                .maybe_write_final_path(CONTAINERFILE.into(), &ctxs.into(), "docker build .", "")
                .unwrap();

            assert_eq!(fs.written(), [FINAL, CONTAINERFILE]);
            assert_data_eq!(
                fs.read(FINAL).unwrap(),
                snapbox::str![[r#"
...
# Pipe this file to (not portable due to usage of local build contexts):
...
"#]]
            );
        });
    }

    #[test]
    fn the_host_workspace_root_is_hidden_behind_pwd() {
        with(green(&[]), async |green, fs| {
            let call = format!(
                "docker build --output=. --build-context=cwd-0123456789abcdef={} -",
                WROOT!("")
            );
            green.maybe_write_final_path(CONTAINERFILE.into(), &[].into(), &call, "").unwrap();

            assert_eq!(fs.written(), [FINAL, CONTAINERFILE]);
            assert_data_eq!(
                fs.read(FINAL).unwrap(),
                snapbox::str![[r#"
...
#   docker build --output=. --build-context=cwd-0123456789abcdef=$PWD - <THIS_FILE

"#]]
            );
        });
    }

    #[test]
    fn the_final_stage_is_appended() {
        with(green(&[]), async |green, fs| {
            fs.file(MD, "this = \"0123456789abcdef\"\n");
            green
                .maybe_write_final_path(CONTAINERFILE.into(), &[].into(), "docker build .", "")
                .unwrap();
            green
                .maybe_append_to_final_path(
                    MD.into(),
                    "\
FROM scratch
COPY --link --from=out-0123456789abcdef /out/crate /crate
"
                    .into(),
                    false,
                )
                .unwrap();

            assert_eq!(fs.written(), [FINAL, MD, CONTAINERFILE]);
            assert_snapshots_eq!(
                fs.read(FINAL).unwrap(),
                snapbox::str![[r#"
FROM rust AS rust-9ef82522f11b51bd
FROM rust-9ef82522f11b51bd AS dep-N-crate
RUN rustc --crate-name crate src/lib.rs

# Pipe this file to:
#  \
#   docker build . <THIS_FILE

FROM scratch
COPY --link --from=out-0123456789abcdef /out/crate /crate

"#]]
            );
        });
    }

    #[test]
    fn a_too_big_recipe_ends_saying_it_is_not_portable() {
        with(green(&[]), async |green, fs| {
            fs.file(MD, "this = \"0123456789abcdef\"\n");
            green
                .maybe_write_final_path(CONTAINERFILE.into(), &[].into(), "docker build .", "")
                .unwrap();
            green.maybe_append_to_final_path(MD.into(), "FROM scratch\n".into(), true).unwrap();

            let written = fs.read(FINAL).unwrap();
            let last = written.lines().last().unwrap();
            assert!(last.starts_with("# Not portable: too big for the builder"), "{written}");
        });
    }
}
