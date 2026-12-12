use anyhow::{Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use gix_config::{File, Source};
use log::info;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{
    dirs::Paths,
    stage::{AsBlock, AsStage, NamedStage, Stage},
    sys::{fs, git},
};

const HOME: &str = "git/checkouts";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub(crate) struct Checkouts {
    stage: Stage,
    repo: String,
    commit: String,
    mount: Utf8PathBuf,
}

impl AsBlock for Checkouts {
    fn as_block(&self) -> Option<String> {
        let Self { stage, repo, commit, .. } = self;
        Some(format!("\nFROM scratch AS {stage}\n{add}", add = add_step(repo, commit)))
    }
}

/// Fetches `repo` at `commit`, however its URL is spelled. Builds and prebuild share this.
pub(crate) fn add_step(repo: &str, commit: &str) -> String {
    let repo = bare(repo);
    // Add .git suffix, otherwise ADD fetches a webpage, not a repo!
    let git =
        if repo.contains("/git.sr.ht/") || repo.contains("@git.sr.ht:") { "" } else { ".git" };
    format!("ADD --keep-git-dir=false \\\n  {repo}{git}#{commit} /\n")
}

fn bare(repo: &str) -> &str {
    let repo = repo.trim_end_matches('/');
    repo.strip_suffix(".git").unwrap_or(repo)
}

impl AsStage for Checkouts {
    fn name(&self) -> &Stage {
        &self.stage
    }

    fn mounts(&self) -> impl IntoIterator<Item = (Option<Utf8PathBuf>, Utf8PathBuf, bool)> {
        [(None, self.mount.clone(), false)]
    }
}

/// <https://docs.docker.com/reference/dockerfile/#add---keep-git-dir>
/// `--build-arg BUILDKIT_CONTEXT_KEEP_GIT_DIR=0` <https://docs.docker.com/engine/reference/builder/#buildkit-built-in-build-args>
pub(crate) async fn as_stage(paths: &Paths, pkg_manifest_dir: &Utf8Path) -> Result<NamedStage> {
    let workdir = paths.git_mount(pkg_manifest_dir).expect("we asserted path prefix");

    // From the checkout's root, not from the crate's dir: that may be within a git submodule,
    // which has its own repository. BuildKit's ADD then fetches the submodule along.
    let head = git().fetch_head(&workdir)?;
    info!("opening (RO) git db head file: {head}");
    // e.g.: $CARGO_HOME/git/db/remarkable-tools-9f4e9942cc4e93a3/FETCH_HEAD
    let head = fs().read_to_string(&head).map_err(|e| anyhow!("Failed reading {head}: {e}"))?;
    let head = head.trim();

    let (fetched, repo) = commit_and_repo(head)?;
    let repo = bare(repo);

    // Don't trust FETCH_HEAD for the commit: it is about the last time cargo fetched into this
    // repository's db, not about this checkout. That fetch may have been for another dependency
    // on the same repository, at another revision. And when a dependency asks for an annotated
    // tag, FETCH_HEAD names the tag object, not the commit it points to. Instead, read the commit
    // from the checkout itself (its .git/HEAD), only falling back to FETCH_HEAD's when we can't.
    let commit = checked_out(&workdir);
    let Some(commit) = commit.as_deref().or(fetched) else {
        bail!("Failed finding which commit {workdir} is at")
    };

    // Named after the repository's dir, not the crate's: members of a repository share its checkout
    let dir = workdir.parent().unwrap().file_name().unwrap();
    let stage = Stage::checkout(dir, commit)?;

    Ok(NamedStage::Checkouts(Checkouts {
        stage,
        repo: repo.to_owned(),
        commit: commit.to_owned(),
        mount: paths.rewrite_cargo_home(workdir.as_str()).into(),
    }))
}

pub(crate) fn real_fetch_head(pkg_manifest_dir: &Utf8Path) -> Result<Utf8PathBuf> {
    // e.g.: "$CARGO_HOME/git/checkouts/cross-f0189a1dc141e2d9/88f49ff"
    let config_path = {
        let (path, _trust) = gix_discover::upwards(pkg_manifest_dir.as_std_path())
            .map_err(|e| anyhow!("Failed getting repository .git/ from {pkg_manifest_dir}: {e}"))?;
        let (repository_dir, _worktree_dir) = path.into_repository_and_work_tree_directories();
        repository_dir.join("config") // discovery gives maybe-nonstandard .git folder name
    };

    let config = File::from_path_no_includes(config_path, Source::Local).map_err(|e| {
        anyhow!("Failed reading repository .git/config from {pkg_manifest_dir}: {e}")
    })?;

    let key = "remote.origin.url";
    let Some(url) = config.string(key) else {
        bail!("Could not find {key} from {pkg_manifest_dir}")
    };
    // e.g.: file://$CARGO_HOME/git/db/remarkable-tools-9f4e9942cc4e93a3

    let url = url.to_string();
    let Some(db_dir) = db_dir(&url) else {
        bail!("BUG: unexpected repository db path for {pkg_manifest_dir}: {url:?}")
    };
    Ok(db_dir.join("FETCH_HEAD"))
}

/// cargo percent-encodes it (`Url::from_file_path`)
fn db_dir(url: &str) -> Option<Utf8PathBuf> {
    let url = Url::parse(url).ok().filter(|url| url.scheme() == "file")?;
    Utf8PathBuf::from_path_buf(url.to_file_path().ok()?).ok()
}

#[test]
fn db_dirs() {
    assert_eq!(
        db_dir("file:///home/me/.cargo/git/db/cross-f0189a1dc141e2d9"),
        Some("/home/me/.cargo/git/db/cross-f0189a1dc141e2d9".into())
    );
    assert_eq!(
        db_dir("file:///home/m%C3%A9%20e/.cargo/git/db/cross-f0189a1dc141e2d9"),
        Some("/home/mé e/.cargo/git/db/cross-f0189a1dc141e2d9".into())
    );
    assert_eq!(db_dir("https://github.com/cross-rs/cross"), None);
}

/// The commit `HEAD` of the checkout at `workdir` is at.
fn checked_out(workdir: &Utf8Path) -> Option<String> {
    let git_dir = workdir.join(".git");
    let read = |file: &str| fs().read_to_string(&git_dir.join(file)).ok();
    let mut head = read("HEAD")?;
    if let Some(r#ref) = head.trim().strip_prefix("ref: ") {
        head = read(r#ref)?;
    }
    let head = head.trim();
    let is_hash = matches!(head.len(), 40 | 64) && head.bytes().all(|b| b.is_ascii_hexdigit());
    is_hash.then(|| head.to_owned())
}

/// What a `FETCH_HEAD` says of the last fetch: the repository and, if it was for one, the commit.
///
/// Old cargos (eg. 1.33) fetch all branches and tags: each gets its line, none tells which is used.
fn commit_and_repo(head: &str) -> Result<(Option<&str>, &str)> {
    let head = head.lines().last().unwrap_or_default();
    let mut fields = head.splitn(3, '\t');
    let (Some(commit), Some(merge), Some(rhs)) = (fields.next(), fields.next(), fields.next())
    else {
        bail!("BUG: unexpected repository head contents: {head:?}")
    };
    let repo = rhs.split_once("' of ").map_or(rhs, |(_, repo)| repo);
    Ok((merge.is_empty().then_some(commit), repo))
}

#[test]
fn try_commit_and_repo_of_old_cargos() {
    let head = "\
6b5fe1c6344e9e2dc979ab3ce797e755c63a5159\tnot-for-merge\ttag 'v8.7.1' of https://github.com/sharkdp/fd.git
d9c4e6239fc1807bce1bb6aca4426f3880230a84\tnot-for-merge\ttag 'v9.0.0' of https://github.com/sharkdp/fd.git";
    assert_eq!(commit_and_repo(head).unwrap(), (None, "https://github.com/sharkdp/fd.git"));
    assert!(commit_and_repo("").is_err());
}

#[test]
fn try_commit_and_repo() {
    let heads = vec![
        "a89c01034a6c17db095c806132ca828bbf1e8830\t\t'a89c01034a6c17db095c806132ca828bbf1e8830' of https://github.com/fenollp/reMarkable-tools.git",
        "a89c01034a6c17db095c806132ca828bbf1e8830\t\thttps://github.com/fenollp/reMarkable-tools.git",

"b06ba3063ff3b3bd0bf419211eb98dcb15dc1b53	not-for-merge	branch 'ctl2' of https://gitlab.inria.fr/coccinelle/coccinelleforrust.git
267449bca2467458f55b7e972602dc9a42eabdba	not-for-merge	branch 'disjunctions' of https://gitlab.inria.fr/coccinelle/coccinelleforrust.git
4dffbb8b59449fcddf1865372e84cf021a9685d7	not-for-merge	branch 'fix_types' of https://gitlab.inria.fr/coccinelle/coccinelleforrust.git
05377dacce6d24bf0b109239d91b13ee3059e84e	not-for-merge	branch 'fixmatch' of https://gitlab.inria.fr/coccinelle/coccinelleforrust.git
cca5eab3fef7c27f9006162c915430d87242c64f	not-for-merge	branch 'get_constants' of https://gitlab.inria.fr/coccinelle/coccinelleforrust.git
f584837349164346bdb25a2b7cbd41db8714fd81	not-for-merge	branch 'get_constants5' of https://gitlab.inria.fr/coccinelle/coccinelleforrust.git
ec0dc54b8947cb702eda8338741222983a58ed5d	not-for-merge	branch 'kangrejos25' of https://gitlab.inria.fr/coccinelle/coccinelleforrust.git
3fb0c2235ebd3aaf9558d0c894a70afe5be57de7	not-for-merge	branch 'macros' of https://gitlab.inria.fr/coccinelle/coccinelleforrust.git
04050b76b29d18d31761e65defada259cc20a28b	not-for-merge	branch 'main' of https://gitlab.inria.fr/coccinelle/coccinelleforrust.git
fe7f52822f070fcecb0414303ab0260f6476e20c	not-for-merge	branch 'match_from_ast' of https://gitlab.inria.fr/coccinelle/coccinelleforrust.git
4178cd4f66b910a16223ed55ede009b016fae1a9	not-for-merge	branch 'new_disj' of https://gitlab.inria.fr/coccinelle/coccinelleforrust.git
2e2312b7858723aa3e605d5365a121e4204ab726	not-for-merge	branch 'rules_add' of https://gitlab.inria.fr/coccinelle/coccinelleforrust.git
bd7179632efe2706027dda332d3db458e49b4b90	not-for-merge	branch 'scripting' of https://gitlab.inria.fr/coccinelle/coccinelleforrust.git
a17c2370938371490f80dcbcf0518eb3dc977c48	not-for-merge	branch 'smpl_parser' of https://gitlab.inria.fr/coccinelle/coccinelleforrust.git
2fed10cf1550e489a02766d16f3d6f45372862d6	not-for-merge	branch 'targetwork' of https://gitlab.inria.fr/coccinelle/coccinelleforrust.git
1b40daa1dddeb263405d8d781e32ceeb3bd98fbe	not-for-merge	branch 'tmp_auto' of https://gitlab.inria.fr/coccinelle/coccinelleforrust.git
a65958e30fcd5be78c8a2f27672ac6aa0112a0b8	not-for-merge	branch 'typeinference' of https://gitlab.inria.fr/coccinelle/coccinelleforrust.git
afdb33ed8111305dd15a26abba89f10ed1c65680	not-for-merge	branch 'wpproblems' of https://gitlab.inria.fr/coccinelle/coccinelleforrust.git
a89c01034a6c17db095c806132ca828bbf1e8830		https://github.com/fenollp/reMarkable-tools.git",

    ];
    let res: Vec<_> = heads.into_iter().map(|head| commit_and_repo(head).unwrap()).collect();
    assert_eq!(res.len(), 3);
    for res in res {
        assert_eq!(
            res,
            (
                Some("a89c01034a6c17db095c806132ca828bbf1e8830"),
                "https://github.com/fenollp/reMarkable-tools.git"
            )
        );
    }
}

impl Paths {
    #[must_use]
    pub(crate) fn checkouts_home(&self) -> Utf8PathBuf {
        self.cargo_home.join(HOME)
    }

    #[must_use]
    pub(crate) fn is_checkout(&self, path: &Utf8Path) -> bool {
        path.starts_with(self.checkouts_home())
    }

    fn git_mount(&self, path: &Utf8Path) -> Option<Utf8PathBuf> {
        if self.is_checkout(path) {
            let n = self.cargo_home.components().count() + 2/*HOME's components*/ + 2/*repo's components*/;
            return Some(path.components().take(n).collect());
        }
        None
    }
}

#[test]
fn gitmount() {
    let paths = Paths { cargo_home: "$CARGO_HOME".into(), ..Default::default() };

    for path in [
        "$CARGO_HOME/git/checkouts/code_reload-a4960c8e3a9a144c/fc16bd2".into(),
        "$CARGO_HOME/git/checkouts/code_reload-a4960c8e3a9a144c/fc16bd2/blip/blop".into(),
    ] {
        assert_eq!(
            Some("$CARGO_HOME/git/checkouts/code_reload-a4960c8e3a9a144c/fc16bd2".into()),
            paths.git_mount(path)
        );
    }
}

#[cfg(test)]
mod as_stage {
    use camino::Utf8PathBuf;

    use super::{Paths, as_stage};
    use crate::{
        stage::{AsBlock, AsStage, NamedStage},
        sys::{
            Sys,
            fake::{FakeFs, FakeGit},
        },
    };

    const COMMIT: &str = "df9b810011cd416b8e3fc02911f2f496acb8475e";
    const URL: &str = "https://github.com/fenollp/buildxargs.git";
    const SUBMODULE_HEAD: &str =
        "0123456789abcdef0123456789abcdef01234567\t\thttps://github.com/fenollp/submodule.git";

    fn stage(path_within_repo: &str, fetch_head: &str) -> NamedStage {
        stage_of(path_within_repo, fetch_head, &[])
    }

    fn stage_of(path_within_repo: &str, fetch_head: &str, git_dir: &[(&str, &str)]) -> NamedStage {
        let cargo_home: Utf8PathBuf = "/home/u/.cargo".into();
        let db = cargo_home.join("git/db/buildxargs-76dd4ee9dadcdcf0/FETCH_HEAD");
        let mut manifest_dir = cargo_home.join("git/checkouts/buildxargs-76dd4ee9dadcdcf0/df9b810");
        let root = manifest_dir.clone();
        if !path_within_repo.is_empty() {
            manifest_dir = manifest_dir.join(path_within_repo);
        }
        let fs = FakeFs::new();
        fs.file(&db, fetch_head);
        for (file, content) in git_dir {
            fs.file(root.join(".git").join(file), content);
        }
        // A submodule has a repository of its own, from another db
        let submodule_db =
            cargo_home.join("git/db/buildxargs-submodule-0123456789abcdef/FETCH_HEAD");
        fs.file(&submodule_db, SUBMODULE_HEAD);
        let git =
            FakeGit::with_heads([(&root, db), (&manifest_dir.join("submodule"), submodule_db)]);
        let _guard = Sys::install(Sys { fs, git, ..Sys::fake() });

        let paths = Paths { cargo_home, ..Default::default() };
        let fut = as_stage(&paths, &manifest_dir);
        tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(fut).unwrap()
    }

    #[test]
    fn a_crate_at_the_root_of_its_repo() {
        assert_snapshots_eq!(
            stage("", &format!("{COMMIT}\t\t{URL}")).describe(),
            snapbox::str![[r#"
[Checkouts]
stage = "checkout-buildxargs-76dd4ee9dadcdcf0-df9b810011cd416b8e3fc02911f2f496acb8475e"
repo = "https://github.com/fenollp/buildxargs"
commit = "df9b810011cd416b8e3fc02911f2f496acb8475e"
mount = "$CARGO_HOME/git/checkouts/buildxargs-76dd4ee9dadcdcf0/df9b810"

# as_block
FROM scratch AS checkout-buildxargs-76dd4ee9dadcdcf0-df9b810011cd416b8e3fc02911f2f496acb8475e
ADD --keep-git-dir=false \
  https://github.com/fenollp/buildxargs.git#df9b810011cd416b8e3fc02911f2f496acb8475e /

# mounts
(all) -> $CARGO_HOME/git/checkouts/buildxargs-76dd4ee9dadcdcf0/df9b810

"#]]
        );
    }

    /// (corpus: asterinas's members used to each get a stage `ADD`ing the same thing)
    #[test]
    fn workspace_members_share_a_stage() {
        let head = format!("{COMMIT}\t\t{URL}");
        let [root, member, nested] = ["", "member", "crates/nested"].map(|m| stage(m, &head));
        assert_eq!(root, member);
        assert_eq!(root, nested);
    }

    /// (corpus: rapidraw's rawler is in a submodule, at `src-tauri/rawler`)
    #[test]
    fn crates_in_a_submodule_get_the_checkout_of_its_repository() {
        let head = format!("{COMMIT}\t\t{URL}");
        assert_eq!(stage("submodule", &head), stage("", &head));
    }

    #[test_case::test_case(&[("HEAD", "ref: refs/heads/master\n"), ("refs/heads/master", COMMIT)]; "a branch")]
    #[test_case::test_case(&[("HEAD", COMMIT)]; "detached")]
    fn the_checkout_knows_better_than_fetch_head(git_dir: &[(&str, &str)]) {
        let tag_object = "49719919a3ce744c40b314a31ee87c4cb0d8074a";
        let head = format!("{tag_object}\t\ttag '1.0.11' of {URL}");
        let ns = stage_of("member", &head, git_dir);
        assert!(ns.name().ends_with(COMMIT), "{}", ns.name());
        assert!(ns.as_block().unwrap().contains(&format!("{URL}#{COMMIT} /")));
    }

    #[test]
    fn commit_is_fetch_heads_last() {
        let other = "b06ba3063ff3b3bd0bf419211eb98dcb15dc1b53";
        let head = format!(
            "{other}\tnot-for-merge\tbranch 'dev' of {URL}\n{COMMIT}\t\t'{COMMIT}' of {URL}\n"
        );
        let ns = stage("", &head);
        assert!(ns.name().ends_with(COMMIT), "{}", ns.name());
        assert!(!ns.as_block().unwrap().contains(other));
    }

    #[test]
    fn repo_urls_and_dotgit_suffixing() {
        for (fetched, added) in [
            (URL, URL),
            ("https://github.com/fenollp/buildxargs", URL),
            ("https://github.com/fenollp/buildxargs/", URL),
            (
                "https://gitlab.inria.fr/coccinelle/coccinelleforrust",
                "https://gitlab.inria.fr/coccinelle/coccinelleforrust.git",
            ),
            (
                "https://fuchsia.googlesource.com/fargo",
                "https://fuchsia.googlesource.com/fargo.git",
            ),
            ("https://git.sr.ht/~someone/somerepo", "https://git.sr.ht/~someone/somerepo"),
            ("git@git.sr.ht:~someone/somerepo", "git@git.sr.ht:~someone/somerepo"),
        ] {
            let block = stage("", &format!("{COMMIT}\t\t{fetched}")).as_block().unwrap();
            assert!(block.contains(&format!("  {added}#{COMMIT} /")), "{fetched}: {block}");
        }
    }
}

#[cfg(test)]
mod fetch_head_for_all {
    use proptest::prelude::*;

    use super::commit_and_repo;

    const COMMIT: &str = "[0-9a-f]{40}";
    const URL: &str = "https://[a-z]{1,8}\\.[a-z]{2,3}(/[a-zA-Z0-9_.~-]{1,10}){1,3}";

    proptest! {
        #[test]
        fn last_line_tells_commit_and_repo(
            branches in proptest::collection::vec((COMMIT, "[a-z_0-9]{1,8}", URL), 0..4),
            commit in COMMIT,
            url in URL,
            quoted in any::<bool>(),
            trailing_newline in any::<bool>(),
        ) {
            let mut head: String = branches
                .iter()
                .map(|(c, b, u)| format!("{c}\tnot-for-merge\tbranch '{b}' of {u}\n"))
                .collect();
            head += &if quoted { format!("{commit}\t\t'{commit}' of {url}") } else { format!("{commit}\t\t{url}") };
            if trailing_newline {
                head.push('\n');
            }
            prop_assert_eq!(commit_and_repo(head.trim()).unwrap(), (Some(commit.as_str()), url.as_str()));
        }
    }
}
