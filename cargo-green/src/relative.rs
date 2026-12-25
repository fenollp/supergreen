use std::{collections::BTreeSet, fmt::Write as _, io::Read as _, iter::once};

use anyhow::{Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use log::{debug, info, warn};
use serde::{Deserialize, Serialize};

use crate::{
    dirs::virtual_target_dir,
    ext::sha256_hex,
    md::MdId,
    stage::{AsBlock, AsStage, NamedStage, Stage},
    sys::fs,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub(crate) struct Relative {
    stage: Stage,
    pwd: Utf8PathBuf,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    keep: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    lose: Vec<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    dockerignore: Option<Utf8PathBuf>,

    /// What got appended to a user's `.dockerignore`, to remove once done.
    #[serde(skip)]
    appended: Option<String>,
}

const APPEND_HEAD: &str = "\n# Added by cargo-green, while it builds\n";

impl AsBlock for Relative {}

impl AsStage for Relative {
    fn name(&self) -> &Stage {
        &self.stage
    }

    fn mounts(&self) -> impl IntoIterator<Item = (Option<Utf8PathBuf>, Utf8PathBuf, bool)> {
        let Self { keep, pwd, .. } = self;
        keep.iter().map(move |fname| {
            (Some(format!("/{fname}").into()), format!("{pwd}/{fname}").into(), true)
        })
    }

    fn context(&mut self) -> Option<(Stage, Utf8PathBuf)> {
        let Self { stage, lose, pwd, .. } = self;
        if !lose.is_empty() {
            let dockerignore = pwd.join(".dockerignore");
            //TODO? add .gitignore in there?
            //TODO? exclude everything, only include `git ls-files`?

            let mut lose: Vec<String> = lose
                .iter()
                .chain(once(&".dockerignore".to_owned()))
                .map(|fname| format!("/{fname}\n"))
                .collect();
            lose.sort();
            lose.dedup();
            let lose: String = lose.into_iter().collect();

            if !fs().exists(&dockerignore) {
                if let Err(e) = fs().write(&dockerignore, &lose) {
                    warn!("Failed writing {dockerignore}: {e}");
                }
                self.dockerignore = Some(dockerignore);
            } else {
                // A user's: extended for the time being
                // TODO: special case on symlink
                let appended = format!("{APPEND_HEAD}{lose}");
                match fs().read_to_string(&dockerignore) {
                    Ok(theirs) if theirs.ends_with(&appended) => {} // Some sibling call's doing
                    Ok(_) => match fs().append(&dockerignore, &appended) {
                        Ok(()) => self.appended = Some(appended),
                        Err(e) => warn!("Failed extending {dockerignore}: {e}"),
                    },
                    Err(e) => warn!("Failed reading {dockerignore}: {e}"),
                }
            }
        }
        Some((stage.to_owned(), pwd.to_owned()))
    }
}

impl Drop for Relative {
    fn drop(&mut self) {
        if let Some(ref dockerignore) = self.dockerignore {
            let _ = fs().remove_file(dockerignore);
        }
        if let Some(ref appended) = self.appended {
            let dockerignore = self.pwd.join(".dockerignore");
            if let Ok(txt) = fs().read_to_string(&dockerignore)
                && let Some(theirs) = txt.strip_suffix(appended)
            {
                let _ = fs().write(&dockerignore, theirs);
            }
        }
    }
}

/// Hashes what a stage reads of a build context: what's under `source` (all of it if None), names,
/// kinds, exec bits and contents. The same files, the same digest: so results of local code can be
/// named after what it is, as cargo names it the same across edits. Not what its `.dockerignore`
/// names (as [`Relative`] writes it: `/path`s), nor what that leaves out anyway (`.git`, dirs
/// tagged `CACHEDIR.TAG` such as target dirs): builds write there.
pub(crate) fn contents_hash(root: &Utf8Path, source: Option<&str>) -> Result<String> {
    fn walk(
        root: &Utf8Path,
        rel: &str,
        ignored: &BTreeSet<String>,
        acc: &mut String,
    ) -> Result<()> {
        let path = root.join(rel);
        if fs().is_symlink(&path) {
            let target = fs().read_link(&path)?;
            writeln!(acc, "l {rel:?} {target:?}")?;
        } else if fs().is_dir(&path) {
            if fs().exists(&path.join("CACHEDIR.TAG")) {
                return Ok(());
            }
            writeln!(acc, "d {rel:?}")?;
            let mut names: Vec<_> = (fs().read_dir(&path))
                .map_err(|e| anyhow!("Failed listing {path}: {e}"))?
                .into_iter()
                .filter_map(|p| p.file_name().map(ToOwned::to_owned))
                .collect();
            names.sort();
            for name in names {
                let rel = if rel.is_empty() { name } else { format!("{rel}/{name}") };
                if !ignored.contains(&rel) {
                    walk(root, &rel, ignored, acc)?;
                }
            }
        } else if fs().is_socket(&path) {
            bail!("Unsupported file type: {path}")
        } else {
            let mode = fs().mode(&path).map_err(|e| anyhow!("Failed to stat {path}: {e}"))?;
            let mut contents = vec![];
            let _ = (fs().open(&path))
                .and_then(|mut f| f.read_to_end(&mut contents))
                .map_err(|e| anyhow!("Failed reading {path}: {e}"))?;
            writeln!(acc, "f {rel:?} {} {}", mode & 0o111 != 0, sha256_hex(contents))?;
        }
        Ok(())
    }
    let mut ignored: BTreeSet<String> = [".dockerignore", ".git"].map(Into::into).into();
    if let Ok(txt) = fs().read_to_string(&root.join(".dockerignore")) {
        // Patterns other than plain paths only make for digests that change more often
        ignored.extend(
            txt.lines()
                .map(|l| l.trim().trim_matches('/'))
                .filter(|l| !l.is_empty() && !l.contains(['*', '?', '[', '!', '#']))
                .map(Into::into),
        );
    }
    let rel = source.unwrap_or_default().trim_matches('/');
    let mut acc = String::new();
    if !ignored.contains(rel) {
        walk(root, rel, &ignored, &mut acc)?;
    }
    Ok(sha256_hex(acc))
}

/// NOTE: build contexts have to be directories, can't be files.
/// ```
/// failed to get build context path {$HOME/wefwefwef/supergreen.git/Cargo.lock <nil>}: not a directory
/// ```
///
/// The target dir is never part of the sources.
pub(crate) async fn as_stage(
    mdid: MdId,
    pwd: &Utf8Path,
    target_dir: &Utf8Path,
) -> Result<NamedStage> {
    info!("mounting {}files under {pwd}", if fs().is_dir(&pwd.join(".git")) { "git " } else { "" });
    let inside = target_dir.strip_prefix(pwd).ok().filter(|rel| !rel.as_str().is_empty());

    let (keep, mut lose) = {
        let mut entries =
            fs().read_dir(pwd).map_err(|e| anyhow!("Failed reading dir {pwd:?}: {e}"))?;
        entries.sort(); // deterministic iteration
        entries.iter().filter_map(|p| p.file_name()).map(ToOwned::to_owned).partition(|fname| {
            if fname == ".dockerignore" {
                debug!("excluding {fname}");
                return false;
            }
            if fname == virtual_target_dir().trim_start_matches('/') {
                debug!("excluding {fname} or it will clash with internal target dir");
                return false;
            }
            if fname == ".git" && fs().is_dir(&pwd.join(fname)) {
                debug!("excluding {fname} dir");
                return false; // Skip copying .git dir
            }
            if inside.is_some_and(|rel| rel == fname) {
                debug!("excluding {fname}: it is the target dir");
                return false;
            }
            if fs().exists(&pwd.join(fname).join("CACHEDIR.TAG")) {
                debug!("excluding {fname} dir");
                return false; // Test for existence of ./target/CACHEDIR.TAG See https://bford.info/cachedir/
            }
            debug!("keeping {fname}");
            true
        })
    };
    for fname in &keep {
        lose_tagged_dirs(&pwd.join(fname), Utf8PathBuf::from(fname), 1, &mut lose);
    }
    if let Some(rel) = inside    // However deep
        && keep.iter().any(|fname| rel.starts_with(fname))
        && !lose.iter().any(|lost| rel == lost)
    {
        debug!("excluding {rel}: it is the target dir");
        lose.push(rel.to_string());
    }

    Ok(NamedStage::Relative(Relative {
        stage: Stage::local(mdid),
        pwd: pwd.to_owned(),
        keep,
        lose,
        dockerignore: None,
        appended: None,
    }))
}

/// Tagged dirs (have a "CACHEDIR.TAG" file) MAY be nested (deep) under the crate's ./local/path
/// (e.g. with CARGO_TARGET_DIR=target/check in src/ => src/target/check/CACHEDIR.TAG)
fn lose_tagged_dirs(dir: &Utf8Path, rel: Utf8PathBuf, depth: usize, lose: &mut Vec<String>) {
    const MAX_DEPTH: usize = 4; // TODO: make this bigger? have an experiment knob for it?
    if depth > MAX_DEPTH || fs().is_symlink(dir) || !fs().is_dir(dir) {
        return;
    }
    let Ok(entries) = fs().read_dir(dir) else { return };
    let mut entries: Vec<_> =
        entries.iter().filter_map(|p| p.file_name()).map(ToOwned::to_owned).collect();
    entries.sort(); // deterministic iteration
    for fname in entries {
        if fname == ".git" {
            continue;
        }
        let (dir, rel) = (dir.join(&fname), rel.join(&fname));
        if fs().exists(&dir.join("CACHEDIR.TAG")) {
            debug!("excluding {rel} dir");
            lose.push(rel.into_string());
            continue;
        }
        lose_tagged_dirs(&dir, rel, depth + 1, lose);
    }
}

#[cfg(test)]
mod as_stage {
    use std::sync::Arc;

    use super::as_stage;
    use crate::{
        stage::{AsStage, NamedStage},
        sys::{Sys, fake::FakeFs},
    };

    macro_rules! CWD {
        ($path:literal) => {
            concat!("/home/u/mycrate", $path)
        };
    }

    const CRATE: &[&str] = &["/Cargo.toml", "/src/main.rs", "/.git/HEAD", "/target/CACHEDIR.TAG"];

    fn with(files: &[&str], f: impl AsyncFnOnce(NamedStage, Arc<FakeFs>) -> ()) {
        with_target_dir(files, CWD!("/target"), f);
    }

    fn with_target_dir(
        files: &[&str],
        target_dir: &str,
        f: impl AsyncFnOnce(NamedStage, Arc<FakeFs>) -> (),
    ) {
        let fs = FakeFs::new();
        fs.pushd(CWD!(""));
        for fname in files {
            fs.file(fname, "");
        }
        fs.popd();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
            let mdid = 0x5555555555555555_u64;
            let stage = as_stage(mdid.into(), CWD!("").into(), target_dir.into()).await.unwrap();
            f(stage, fs).await;
        });
    }

    #[test]
    fn some_crate_dir() {
        with(CRATE, async |stage, _fs| {
            snapbox::assert_data_eq!(
                stage.describe(),
                snapbox::str![[r#"
[Relative]
stage = "cwd-5555555555555555"
pwd = "/home/u/mycrate"
keep = [
    "Cargo.toml",
    "src",
]
lose = [
    ".git",
    "target",
]
...
# mounts
/Cargo.toml -> /home/u/mycrate/Cargo.toml
/src -> /home/u/mycrate/src

"#]]
            );
        });
    }

    #[test]
    fn what_is_left_out() {
        let files = [
            "/Cargo.toml",
            "/.dockerignore",      // Ours to write
            "/build/CACHEDIR.TAG", // A --target-dir by another name
            "/target/debug/x",
            "/.jj/repo/store/type", // Not special
            "/.git",                // Kept
        ];
        with(&files, async |stage, _fs| {
            snapbox::assert_data_eq!(
                stage.describe(),
                snapbox::str![[r#"
[Relative]
stage = "cwd-5555555555555555"
pwd = "/home/u/mycrate"
keep = [
    ".git",
    ".jj",
    "Cargo.toml",
]
lose = [
    ".dockerignore",
    "build",
    "target",
]
...
# mounts
/.git -> /home/u/mycrate/.git
/.jj -> /home/u/mycrate/.jj
/Cargo.toml -> /home/u/mycrate/Cargo.toml

"#]]
            );
        });
    }

    #[test]
    fn roundtrips_with_nothing_to_keep_or_lose() {
        let toml = "stage = \"cwd-5555555555555555\"\npwd = \"/home/u/mycrate\"\n";
        let stage: super::Relative = toml::from_str(toml).unwrap();
        assert_eq!(toml::to_string(&stage).unwrap(), toml);
    }

    #[test]
    fn the_dockerignore_lives_as_long_as_the_stage() {
        with(CRATE, async |mut stage, fs| {
            let _ = stage.context(); // Touches .dockerignore
            snapbox::assert_data_eq!(
                toml::to_string_pretty(&stage).unwrap(),
                snapbox::str![[r#"
[Relative]
stage = "cwd-5555555555555555"
pwd = "/home/u/mycrate"
keep = [
    "Cargo.toml",
    "src",
]
lose = [
    ".git",
    "target",
]
dockerignore = "/home/u/mycrate/.dockerignore"

"#]]
            );
            snapbox::assert_data_eq!(
                fs.read(CWD!("/.dockerignore")).unwrap(),
                snapbox::str![[r#"
/.dockerignore
/.git
/target

"#]]
            );
            drop(stage);
            assert_eq!(fs.read(CWD!("/.dockerignore")), None);
        });
    }

    /// A user's `.dockerignore` is extended while the stage lasts, then left as it was.
    #[test]
    fn a_user_dockerignore_is_kept() {
        with(CRATE, async |mut stage, fs| {
            fs.file(CWD!("/.dockerignore"), "/secrets\n");
            let _ = stage.context(); // Touches .dockerignore
            snapbox::assert_data_eq!(
                fs.read(CWD!("/.dockerignore")).unwrap(),
                snapbox::str![[r#"
/secrets

# Added by cargo-green, while it builds
/.dockerignore
/.git
/target

"#]]
            );
            // Another call for the same crate, at the same time
            let mdid = 0x5555555555555555_u64;
            let mut sibling =
                as_stage(mdid.into(), CWD!("").into(), CWD!("/target").into()).await.unwrap();
            let _ = sibling.context();
            drop(sibling);
            drop(stage);
            assert_eq!(fs.read(CWD!("/.dockerignore")).unwrap(), "/secrets\n");
        });
    }

    #[test]
    fn a_nested_target_dir_is_not_mounted() {
        let files = ["/Cargo.toml", "/src/main.rs", "/src/target/check/CACHEDIR.TAG"];
        with(&files, async |mut stage, fs| {
            let _ = stage.context(); // has side effects
            let src_mounts: Vec<_> = stage.mounts().into_iter().map(|(_, src, _)| src).collect();
            assert_eq!(src_mounts, ["/home/u/mycrate/Cargo.toml", "/home/u/mycrate/src"]);
            snapbox::assert_data_eq!(
                fs.read(CWD!("/.dockerignore")).unwrap(),
                snapbox::str![[r#"
/.dockerignore
/src/target/check

"#]]
            );
            drop(stage);
            assert_eq!(fs.read(CWD!("/.dockerignore")), None);
        });
    }

    /// Not deeper than 4 levels, and never under `.git`.
    #[test]
    fn nested_target_dirs_are_lost() {
        let files = [
            "/src/main.rs",
            "/src/target/check/CACHEDIR.TAG",
            "/src/a/b/c/d/target/CACHEDIR.TAG",
            "/src/.git/x/target/CACHEDIR.TAG",
        ];
        with(&files, async |stage, _fs| {
            let NamedStage::Relative(super::Relative { lose, .. }) = &stage else { unreachable!() };
            assert_eq!(lose, &["src/target/check"]);
        });
    }

    #[test]
    fn the_target_dir_is_left_out_even_untagged_and_not_called_target() {
        let files = ["/Cargo.toml", "/src/main.rs", "/out/debug/x", "/outer/y"];
        with_target_dir(&files, CWD!("/out"), async |stage, _fs| {
            let NamedStage::Relative(super::Relative { keep, lose, .. }) = &stage else {
                unreachable!()
            };
            assert_eq!(keep, &["Cargo.toml", "outer", "src"]);
            assert_eq!(lose, &["out"]);
        });
    }

    #[test]
    fn a_deeply_nested_target_dir_is_left_out() {
        let files = ["/src/main.rs", "/src/a/b/c/d/out/debug/x"];
        with_target_dir(&files, CWD!("/src/a/b/c/d/out"), async |stage, _fs| {
            let NamedStage::Relative(super::Relative { keep, lose, .. }) = &stage else {
                unreachable!()
            };
            assert_eq!(keep, &["src"]);
            assert_eq!(lose, &["src/a/b/c/d/out"]);
        });

        // Listed once, when also tagged
        let files = ["/src/main.rs", "/src/out/CACHEDIR.TAG"];
        with_target_dir(&files, CWD!("/src/out"), async |stage, _fs| {
            let NamedStage::Relative(super::Relative { lose, .. }) = &stage else { unreachable!() };
            assert_eq!(lose, &["src/out"]);
        });
    }

    #[test]
    fn a_target_dir_holding_the_package_gets_fully_mounted() {
        for target_dir in [CWD!(""), "/home/u"] {
            with_target_dir(&["/Cargo.toml", "/src/main.rs"], target_dir, async |stage, _fs| {
                let NamedStage::Relative(super::Relative { keep, lose, .. }) = &stage else {
                    unreachable!()
                };
                assert_eq!(keep, &["Cargo.toml", "src"]);
                assert!(lose.is_empty(), "{lose:?}");
            });
        }
    }
}

#[cfg(test)]
mod context_keys_for_all {
    use std::collections::BTreeMap;

    use camino::Utf8PathBuf;
    use proptest::prelude::*;

    use super::contents_hash;
    use crate::sys::Sys;

    proptest! {
        #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]

        #[test]
        fn only_read_files_key_contexts(
            files in prop::collection::btree_map("[a-z]{1,8}", prop::collection::vec(any::<u8>(), 0..64), 1..8),
            pick in any::<prop::sample::Index>(),
            junk in prop::collection::vec(any::<u8>(), 0..64),
        ) {
            let _guard = Sys::install(Sys::real());
            let files: BTreeMap<String, Vec<u8>> = files;
            let dir = std::env::temp_dir()
                .join(format!("cargo-green-test-ctxs-{}-{:?}", std::process::id(), std::thread::current().id()));
            let dir = Utf8PathBuf::try_from(dir).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::create_dir_all(dir.join("t")).unwrap();
            std::fs::write(dir.join("t/CACHEDIR.TAG"), "").unwrap();
            for (name, contents) in &files {
                std::fs::write(dir.join("src").join(name), contents).unwrap();
            }
            let key = contents_hash(&dir, None).unwrap();

            std::fs::write(dir.join("t/out"), &junk).unwrap();
            std::fs::write(dir.join(".dockerignore"), &junk).unwrap();
            let unread = contents_hash(&dir, None).unwrap();

            let (name, contents) = pick.get(&files.iter().collect::<Vec<_>>()).to_owned();
            let mut edited = contents.clone();
            edited.push(0);
            std::fs::write(dir.join("src").join(name), &edited).unwrap();
            let changed = contents_hash(&dir, None).unwrap();
            std::fs::remove_dir_all(&dir).unwrap();

            prop_assert_eq!(&key, &unread);
            prop_assert_ne!(&key, &changed);
        }
    }
}
