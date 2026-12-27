use std::{
    collections::BTreeSet,
    fmt::Write as _,
    io::Read as _,
    iter::once,
    time::{Duration, SystemTime},
};

use anyhow::{Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use log::{debug, info, warn};
use serde::{Deserialize, Serialize};

use crate::{
    dirs::virtual_target_dir,
    ext::sha256_hex,
    green::Green,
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

    /// Where picked files got copied (see [`Picks`]): the build context, in place of `pwd`.
    /// As each `.dockerignore` serves all of a dir's contexts, which then would lose each other's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    picked: Option<Utf8PathBuf>,
}

const APPEND_HEAD: &str = "\n# Added by cargo-green, while it builds\n";

impl AsBlock for Relative {}

impl Relative {
    /// Where its files got picked from (see [`Picks`]), if they were
    #[must_use]
    pub(crate) fn picked_from(&self) -> Option<&Utf8Path> {
        self.picked.as_ref().map(|_| self.pwd.as_path())
    }
}

/// Whether a build failed reading files: those of other packages maybe, as builds see only their
/// own (see [`Picks`]). E.g. rustc's `include_str!` or `mod` (E0583), a build script's `fs::read`.
#[must_use]
pub(crate) fn misses_files<'a>(e: &str, mut said: impl Iterator<Item = &'a str>) -> bool {
    const MISSING: &[&str] =
        &["No such file or directory", "couldn't read `", "file not found for module"];
    let misses = |txt: &str| MISSING.iter().any(|missing| txt.contains(missing));
    misses(e) || said.any(misses)
}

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
        if let Some(ref picked) = self.picked {
            return Some((self.stage.to_owned(), picked.to_owned()));
        }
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
    picks: Option<(&Picks, &Utf8Path)>,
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
    let mut keep = keep;
    let mut picked = None;
    if let Some((picks, into)) = picks {
        info!("picking files under {pwd} through {picks:?}");
        keep.retain(|fname| {
            let rel = Utf8Path::new(fname);
            let dir = fs().is_dir(&pwd.join(rel)) && !fs().is_symlink(&pwd.join(rel));
            if dir && !picks.descend(rel) {
                debug!("excluding {fname}: no picked files there");
                lose.push(fname.to_owned());
                return false;
            }
            if dir && !picks.whole(rel) {
                lose_unpicked(pwd, rel, picks, &mut lose);
            }
            true
        });
        lose.sort();
        lose.dedup();
        picked = Some(copy_picked(pwd, &keep, &lose, into)?);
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
        picked,
    }))
}

/// Copies what's kept of `pwd` into a dir of `root`'s named after its contents (see
/// [`contents_hash`]), unless one already is: then its files are these.
fn copy_picked(
    pwd: &Utf8Path,
    keep: &[String],
    lose: &[String],
    root: &Utf8Path,
) -> Result<Utf8PathBuf> {
    fn copy(pwd: &Utf8Path, rel: &Utf8Path, lose: &[String], into: &Utf8Path) -> Result<()> {
        let (src, dst) = (pwd.join(rel), into.join(rel));
        if lose.iter().any(|lost| rel == lost) || rel.file_name() == Some(".git") {
            return Ok(());
        }
        if fs().is_symlink(&src) {
            let target = fs().read_link(&src)?;
            fs().symlink_file(&target, &dst).map_err(|e| anyhow!("Failed linking {dst}: {e}"))?;
        } else if fs().is_dir(&src) {
            if fs().exists(&src.join("CACHEDIR.TAG")) {
                return Ok(()); // However deep: as contents_hash
            }
            fs().create_dir_all(&dst).map_err(|e| anyhow!("Failed to `mkdir -p {dst}`: {e}"))?;
            let mut names: Vec<_> = (fs().read_dir(&src))
                .map_err(|e| anyhow!("Failed listing {src}: {e}"))?
                .into_iter()
                .filter_map(|p| p.file_name().map(ToOwned::to_owned))
                .collect();
            names.sort();
            for name in names {
                copy(pwd, &rel.join(name), lose, into)?;
            }
        } else {
            let mode = fs().mode(&src).map_err(|e| anyhow!("Failed to stat {src}: {e}"))?;
            let mut contents = vec![];
            let _ = (fs().open(&src))
                .and_then(|mut f| f.read_to_end(&mut contents))
                .map_err(|e| anyhow!("Failed reading {src}: {e}"))?;
            (fs().write_atomic_bytes(&dst, &contents, mode & 0o7777))
                .map_err(|e| anyhow!("Failed writing {dst}: {e}"))?;
        }
        Ok(())
    }

    let new = root.join(format!(".new-{}", std::process::id()));
    let _ = fs().remove_dir_all(&new);
    fs().create_dir_all(&new).map_err(|e| anyhow!("Failed to `mkdir -p {new}`: {e}"))?;
    let copied = keep.iter().try_for_each(|fname| copy(pwd, fname.as_str().into(), lose, &new));
    let hash = copied.and_then(|()| contents_hash(&new, None));
    let dir = match hash {
        Ok(hash) => root.join(hash),
        Err(e) => {
            let _ = fs().remove_dir_all(&new);
            return Err(e);
        }
    };
    if fs().is_dir(&dir) {
        let _ = fs().remove_dir_all(&new);
        let _ = fs().touch(&dir); // In use: see gc_picked
        return Ok(dir);
    }
    if let Err(e) = fs().rename(&new, &dir) {
        let _ = fs().remove_dir_all(&new);
        // Another build was quicker
        if !fs().is_dir(&dir) {
            bail!("Failed moving {new} to {dir}: {e}")
        }
    }
    info!("picked files of {pwd} copied to {dir}");
    gc_picked(root, &dir);
    Ok(dir)
}

/// Picked files stay for this long once last used: builds see them as long as they run.
const PICKED_FOR: Duration = Duration::from_hours(24);

/// Removes picked files last used long ago (see [`PICKED_FOR`]), but `fresh`'s. Each package's
/// edits make more of them.
fn gc_picked(root: &Utf8Path, fresh: &Utf8Path) {
    let Ok(dirs) = fs().read_dir(root) else { return };
    let now = SystemTime::now();
    for dir in dirs.iter().filter(|dir| *dir != fresh) {
        let old = match fs().stamp(dir) {
            Ok(stamp) => now.duration_since(stamp.modified).is_ok_and(|age| age > PICKED_FOR),
            Err(_) => false,
        };
        if old {
            debug!("removing picked files last used over {PICKED_FOR:?} ago: {dir}");
            let _ = fs().remove_dir_all(dir);
        }
    }
}

/// Which of `$PWD`'s files a local package's builds see. Those that `cargo package --list` names
/// under the package, `$PWD`'s own files (e.g. a workspace's `Cargo.toml` or a `README.md` that
/// some `include_str!` reads) and the dir of the crate's root when that's outside the package.
/// The rest is left out (see [`Relative`]'s `lose`): edits there change neither what the
/// package's results are named after nor whether they're reused.
///
/// NOTE: a build reading files out of these fails (e.g. a `build.rs` reading `../proto/`): with
/// experiment `packagelistfallback`, it then gets built again seeing all of them (see
/// [`misses_files`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Picks {
    /// The package's dir, under `$PWD`. Everything when empty.
    pkg: Utf8PathBuf,
    /// Dirs kept whole
    also: Vec<Utf8PathBuf>,
    /// Sorted: the package's files, under `$PWD`. All of the package's when empty.
    listed: Vec<Utf8PathBuf>,
}

impl Picks {
    /// Whether some picked file may be under (or be) `rel`
    #[must_use]
    fn descend(&self, rel: &Utf8Path) -> bool {
        let towards = |dir: &Utf8Path| rel.starts_with(dir) || dir.starts_with(rel);
        if self.also.iter().any(|dir| towards(dir)) {
            return true;
        }
        if self.listed.is_empty() || !rel.starts_with(&self.pkg) {
            return towards(&self.pkg);
        }
        self.listed.iter().any(|file| file.starts_with(rel))
    }

    /// Whether all that's under `rel` is picked
    #[must_use]
    fn whole(&self, rel: &Utf8Path) -> bool {
        self.also.iter().any(|dir| rel.starts_with(dir))
            || (self.listed.is_empty() && rel.starts_with(&self.pkg))
    }

    /// Whether file `rel` is picked
    #[must_use]
    fn keep(&self, rel: &Utf8Path) -> bool {
        if rel.parent().is_none_or(|parent| parent.as_str().is_empty()) {
            return true; // $PWD's own files
        }
        if self.whole(rel) {
            return true;
        }
        rel.starts_with(&self.pkg) && self.listed.binary_search_by(|had| (**had).cmp(rel)).is_ok()
    }
}

impl Green {
    /// Picks local package `pkg_manifest_dir`'s files (see [`Picks`]), compiling `input`
    pub(crate) async fn picks(
        &self,
        pwd: &Utf8Path,
        pkg_manifest_dir: &Utf8Path,
        input: &Utf8Path,
    ) -> Picks {
        let listed = self.cargo_lists(pkg_manifest_dir).await;
        pick(pwd, pkg_manifest_dir, input, listed)
    }

    /// Tests spawn no `cargo`: without a listing, all of the package gets picked
    #[cfg(test)]
    #[expect(clippy::unused_async)]
    async fn cargo_lists(&self, _: &Utf8Path) -> Option<Vec<String>> {
        None
    }

    /// The package's files, as `cargo package --list` gives them: relative to the package's dir
    #[cfg(not(test))]
    async fn cargo_lists(&self, pkg_manifest_dir: &Utf8Path) -> Option<Vec<String>> {
        use std::process::Stdio;

        use tokio::process::Command;

        let cargo = self.env.get(CARGO!()).map_or("cargo", String::as_str);
        let manifest_path = pkg_manifest_dir.join("Cargo.toml");
        let mut cmd = Command::new(cargo);
        cmd.kill_on_drop(true)
            // Calls rustc to learn of it: through no wrapper, as there's nothing to build
            .env_remove(RUSTC_WRAPPER!())
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .args(["package", "--list", "--frozen", "--allow-dirty"])
            .arg(format!("--manifest-path={manifest_path}"))
            .stdin(Stdio::null());
        let call = format!("{cargo} package --list --manifest-path={manifest_path}");
        debug!("Calling {call}");
        let output = match cmd.output().await {
            Ok(output) => output,
            Err(e) => {
                warn!("Failed to spawn `{call}`: {e}");
                return None;
            }
        };
        if !output.status.success() {
            warn!("`{call}` failed: {}", String::from_utf8_lossy(&output.stderr).trim());
            return None;
        }
        let Ok(listing) = String::from_utf8(output.stdout) else {
            warn!("`{call}` did not answer in UTF-8");
            return None;
        };
        Some(listing.lines().filter(|file| !file.is_empty()).map(ToOwned::to_owned).collect())
    }
}

/// Without a listing, the whole package gets picked
#[must_use]
fn pick(
    pwd: &Utf8Path,
    pkg_manifest_dir: &Utf8Path,
    input: &Utf8Path,
    listed: Option<Vec<String>>,
) -> Picks {
    let Ok(pkg) = pkg_manifest_dir.strip_prefix(pwd).map(ToOwned::to_owned) else {
        warn!("{pkg_manifest_dir} lies outside {pwd}: picking all of it");
        return Picks::default();
    };
    let mut also = vec![];
    if let Some(root) = input.parent().filter(|root| !root.starts_with(&pkg)) {
        also.push(root.to_owned());
    }
    let mut listed: Vec<_> = listed
        .unwrap_or_default()
        .into_iter()
        .map(|file| pkg.join(file))
        // Some are generated (e.g. Cargo.toml.orig, .cargo_vcs_info.json)
        .filter(|rel| fs().exists(&pwd.join(rel)) || fs().is_symlink(&pwd.join(rel)))
        .collect();
    listed.sort();
    listed.dedup();
    Picks { pkg, also, listed }
}

/// Loses what's under `dir` (relative to `pwd`) that's not picked: dirs as a whole when possible
fn lose_unpicked(pwd: &Utf8Path, dir: &Utf8Path, picks: &Picks, lose: &mut Vec<String>) {
    let Ok(entries) = fs().read_dir(&pwd.join(dir)) else { return };
    let mut entries: Vec<_> =
        entries.iter().filter_map(|p| p.file_name()).map(ToOwned::to_owned).collect();
    entries.sort(); // deterministic iteration
    for fname in entries {
        let rel = dir.join(&fname);
        if fname == ".git" || lose.iter().any(|lost| rel == *lost) {
            continue;
        }
        let path = pwd.join(&rel);
        if fs().is_dir(&path) && !fs().is_symlink(&path) {
            if !picks.descend(&rel) {
                lose.push(rel.into_string());
            } else if !picks.whole(&rel) {
                lose_unpicked(pwd, &rel, picks, lose);
            }
        } else if !picks.keep(&rel) {
            lose.push(rel.into_string());
        }
    }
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
            let stage =
                as_stage(mdid.into(), CWD!("").into(), target_dir.into(), None).await.unwrap();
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
                as_stage(mdid.into(), CWD!("").into(), CWD!("/target").into(), None).await.unwrap();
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

#[cfg(test)]
mod picks {
    use std::{sync::Arc, time::Duration};

    use camino::{Utf8Path, Utf8PathBuf};
    use proptest::prelude::*;
    use test_case::test_case;

    use super::{Picks, as_stage, contents_hash, misses_files, pick};
    use crate::{
        stage::{AsStage, NamedStage},
        sys::{Sys, fake::FakeFs, fs as sys_fs},
    };

    const PWD: &str = "/home/u/ws";

    const WORKSPACE: &[&str] = &[
        "Cargo.toml",
        "Cargo.lock",
        "README.md",
        ".git/HEAD",
        "target/CACHEDIR.TAG",
        "crates/a/Cargo.toml",
        "crates/a/src/lib.rs",
        "crates/a/src/b/mod.rs",
        "crates/a/notes.txt",
        "crates/a/benches/data.bin",
        "crates/b/Cargo.toml",
        "crates/b/src/lib.rs",
        "docs/x.md",
        "shared/main.rs",
    ];

    /// What `cargo package --list` gives crates/a: some generated, so not on disk
    const LISTED: &[&str] =
        &[".cargo_vcs_info.json", "Cargo.toml", "Cargo.toml.orig", "src/b/mod.rs", "src/lib.rs"];

    fn with<T>(files: &[&str], f: impl FnOnce(Arc<FakeFs>) -> T) -> T {
        let fs = FakeFs::new();
        fs.pushd(PWD);
        for fname in files {
            fs.file(format!("/{fname}"), fname.as_bytes());
        }
        fs.popd();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        f(fs)
    }

    fn listing() -> Vec<String> {
        LISTED.iter().map(|&file| file.to_owned()).collect()
    }

    fn picks(pkg: &str, input: &str, listed: Option<Vec<String>>) -> Picks {
        pick(PWD.into(), &Utf8Path::new(PWD).join(pkg), input.into(), listed)
    }

    /// The stage's keep and lose, then its build context and the digest of what's there
    fn stage(picks: &Picks) -> (Vec<String>, Vec<String>, Utf8PathBuf, String) {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let (target_dir, into) = ("/home/u/ws/target".into(), "/picked".into());
        let mut stage = rt
            .block_on(as_stage(0x5555_u64.into(), PWD.into(), target_dir, Some((picks, into))))
            .unwrap();
        let (_, uri) = stage.context().unwrap();
        let hash = contents_hash(&uri, None).unwrap();
        assert_eq!(uri.file_name(), Some(hash.as_str()));
        let NamedStage::Relative(ref relative) = stage else { unreachable!() };
        (relative.keep.clone(), relative.lose.clone(), uri, hash)
    }

    #[test]
    fn only_listed_files_of_the_package_and_pwd_s_own() {
        with(WORKSPACE, |_fs| {
            let picks = picks("crates/a", "crates/a/src/lib.rs", Some(listing()));
            let (keep, lose, _, _) = stage(&picks);
            assert_eq!(keep, ["Cargo.lock", "Cargo.toml", "README.md", "crates"]);
            let lost = [
                ".git",
                "crates/a/benches",
                "crates/a/notes.txt",
                "crates/b",
                "docs",
                "shared",
                "target",
            ];
            assert_eq!(lose, lost);
        });
    }

    #[test]
    fn without_a_listing_all_of_the_package() {
        with(WORKSPACE, |_fs| {
            let (_, lose, _, _) = stage(&picks("crates/a", "crates/a/src/lib.rs", None));
            assert_eq!(lose, [".git", "crates/b", "docs", "shared", "target"]);
        });
    }

    #[test]
    fn a_crate_root_out_of_the_package_is_kept_whole() {
        with(WORKSPACE, |_fs| {
            let (_, lose, _, _) = stage(&picks("crates/a", "shared/main.rs", Some(listing())));
            assert!(!lose.iter().any(|lost| lost.starts_with("shared")), "{lose:?}");
        });
    }

    #[test]
    fn a_package_out_of_pwd_gets_all_of_pwd() {
        with(WORKSPACE, |_fs| {
            let picks =
                pick(PWD.into(), "/elsewhere/a".into(), "src/lib.rs".into(), Some(listing()));
            assert_eq!(picks, Picks::default());
            let (_, lose, _, _) = stage(&picks);
            assert_eq!(lose, [".git", "target"]);
        });
    }

    #[test]
    fn edits_to_what_is_not_picked_keep_results_named_the_same() {
        with(WORKSPACE, |fs| {
            let picks = picks("crates/a", "crates/a/src/lib.rs", Some(listing()));
            let (_, _, _, before) = stage(&picks);
            fs.file("/home/u/ws/crates/b/src/lib.rs", "edited");
            fs.file("/home/u/ws/crates/a/notes.txt", "edited");
            let (_, _, _, after) = stage(&picks);
            assert_eq!(before, after);
            fs.file("/home/u/ws/crates/a/src/b/mod.rs", "edited");
            let (_, _, _, edited) = stage(&picks);
            assert_ne!(before, edited);
            assert!(fs.read("/home/u/ws/.dockerignore").is_none(), "contexts apart: none written");
        });
    }

    #[test]
    fn picked_files_go_a_day_after_their_last_use() {
        with(WORKSPACE, |fs| {
            let lib = "/home/u/ws/crates/a/src/lib.rs";
            let picks = picks("crates/a", "crates/a/src/lib.rs", Some(listing()));
            let (_, _, used, _) = stage(&picks);
            fs.file(lib, "edited");
            let (_, _, unused, _) = stage(&picks);
            assert_ne!(used, unused);
            let day = Duration::from_hours(25);
            fs.age(&used, day);
            fs.age(&unused, day);
            fs.file(lib, "crates/a/src/lib.rs");
            let (_, _, again, _) = stage(&picks);
            assert_eq!(again, used, "reverted: picked again");
            fs.file(lib, "edited again");
            let (_, _, fresh, _) = stage(&picks);
            assert!(sys_fs().is_dir(&fresh));
            assert!(sys_fs().is_dir(&used), "used again a moment ago");
            assert!(!sys_fs().is_dir(&unused), "unused for a day");
        });
    }

    #[test_case(
        "error: couldn't read `../proto/a.proto`: No such file or directory (os error 2)",
        true
    )]
    #[test_case("error[E0583]: file not found for module `gen`", true)]
    #[test_case("Os { code: 2, kind: NotFound, message: \"No such file or directory\" }", true)]
    #[test_case("error[E0425]: cannot find value `x` in this scope", false)]
    #[test_case("Runner failed.", false)]
    fn builds_missing_files(said: &str, misses: bool) {
        assert_eq!(misses_files("Runner failed.", [said].into_iter()), misses);
        assert_eq!(misses_files(said, [].into_iter()), misses);
    }

    fn lost(lose: &[String], file: &str) -> bool {
        lose.iter().any(|lost| Utf8Path::new(file).starts_with(lost))
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

        /// Picked files are never left out, the others always are
        #[test]
        fn left_out_is_exactly_what_is_not_picked(
            files in prop::collection::btree_set("[ab]{1,2}(/[ab]{1,2}){0,3}\\.rs", 1..12),
            pkg in "(p(/[ab]{1,2}){0,1})?",
            listed in prop::collection::vec(any::<prop::sample::Index>(), 0..6),
        ) {
            let files: Vec<String> = files.into_iter()
                .map(|file| if pkg.is_empty() { file } else { format!("{pkg}/{file}") })
                .chain(["x.rs".to_owned(), "q/a.rs".to_owned()])
                .collect();
            // Of which none is a prefix dir of another
            let clash = files.iter().any(|f| files.iter().any(|g| g.starts_with(&format!("{f}/"))));
            prop_assume!(!clash);
            let in_pkg: Vec<&String> = files.iter().filter(|f| f.starts_with(&pkg)).collect();
            let listed: Vec<String> = listed.iter()
                .map(|ix| ix.get(&in_pkg).as_str())
                .map(|f| f.strip_prefix(&pkg).unwrap().trim_start_matches('/').to_owned())
                .collect();
            let refs: Vec<&str> = files.iter().map(String::as_str).collect();
            let (picks, lose, copied) = with(&refs, |fs| {
                let input = format!("{pkg}/src/lib.rs");
                let picks = picks(&pkg, input.trim_start_matches('/'), Some(listed));
                let (_, lose, uri, _) = stage(&picks);
                let copied: Vec<bool> = files.iter().map(|f| fs.read(uri.join(f)).is_some()).collect();
                (picks, lose, copied)
            });
            for (file, copied) in files.iter().zip(copied) {
                let picked = picks.keep(file.as_str().into());
                let msg = format!("{file} picked:{picked} copied:{copied} {picks:?} lose:{lose:?}");
                prop_assert_eq!(picked, !lost(&lose, file), "{}", msg);
                prop_assert_eq!(picked, copied, "{}", msg);
            }
        }
    }
}
