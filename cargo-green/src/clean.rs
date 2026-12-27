//! `cargo green clean`: after cargo's own, removes everything we keep outside of projects. All of it
//! can be remade.

use std::{collections::BTreeMap, ffi::OsStr, num::NonZeroUsize, thread::available_parallelism};

use anyhow::{Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use futures::stream::{StreamExt, iter};
use tokio::{runtime::Handle, task::spawn_blocking};

use crate::{
    PKG,
    all_our_envs::CARGOGREEN_RUNNER,
    cache::result,
    chitchat,
    dirs::{Dirs, our_dirs, tmp},
    doctor::disk_usage,
    green::Green,
    redact::Vars,
    runner::Runner,
    stats::human_size,
    sys::fs,
};

/// Reasons for results to be unusable that get told, at most
const REASONS: usize = 5;

/// Runs before anything gets set up: no builder gets created just to be removed.
// FIXME: this cleans what ALL projects share, whereas plain `cargo clean` only applies to the project at hand.
pub(crate) async fn main(env: Vars, runner: Runner, dry_run: bool) -> Result<()> {
    let Some(dirs) = our_dirs()? else { bail!("No dirs of ours without a valid $HOME") };
    let mut green = Green { env, runner, ..Default::default() };
    green.find_cli().await;
    let podman = runner == Runner::Podman && green.has_cli();
    let builders = if podman {
        green.our_podman_builders().await?
    } else if !green.has_builders() {
        green.warn(&format!("Leaving builders alone ({CARGOGREEN_RUNNER}={runner})"));
        vec![]
    } else {
        green.our_builders().await?
    };
    let kept = Kept::find(&dirs, &tmp());

    if dry_run {
        print!("{}", kept.list(&builders));
        green.check_results(&dirs.results).await;
        return Ok(());
    }

    if let Some(sock) = kept.run.iter().find(|sock| chitchat::is_live(sock)) {
        bail!("A build is going ({sock}): run this again once it's over")
    }

    let (listed, mut errors) = (kept.list(&builders), vec![]);
    for name in &builders {
        // Gone from buildx's list even when its daemon can't be reached: its data stays there then
        let removed = if podman {
            green.remove_podman_builder().await
        } else {
            green.remove_builder(name, false).await
        };
        if let Err(e) = removed {
            errors.push(e.to_string());
        }
    }
    errors.extend(kept.remove());
    if !errors.is_empty() {
        bail!("Could not remove everything:\n{}", errors.join("\n"))
    }
    print!("{}", listed.replacen("Would remove", "Removed", 1));
    Ok(())
}

/// `None` with any other argument: cargo's own has parsed (and refused) these, and asking for part of
/// a project to be cleaned (`-p`, `--release`, ...) isn't asking to clean what all projects share.
///
/// TODO: filters, e.g. `--keep-less-than=(1month|10GB)`
#[must_use]
pub(crate) fn is_dry_run<'a>(args: impl Iterator<Item = &'a OsStr>) -> Option<bool> {
    let args = args.collect::<Vec<_>>();
    if args == ["clean"] {
        Some(false)
    } else if args == ["clean", "--dry-run"] {
        Some(true)
    } else {
        None
    }
}

/// What we keep on this host
struct Kept {
    /// Results, unpacked results, stats, ...
    cache: Vec<Utf8PathBuf>,
    /// Sockets, and what comes with them
    var_run: Utf8PathBuf,
    run: Vec<Utf8PathBuf>,
    /// Sentinels and logs
    tmpdir: Utf8PathBuf,
    tmp: Vec<Utf8PathBuf>,
}

impl Kept {
    fn find(Dirs { results, var_run, .. }: &Dirs, tmpdir: &Utf8Path) -> Self {
        let root = results.parent().expect("PROOF: results is a dir of our cache's");
        // Missing dirs hold nothing
        let within = |dir: &Utf8Path| {
            let mut entries = fs().read_dir(dir).unwrap_or_default();
            entries.sort();
            entries
        };

        // Others' are theirs to remove: $TMPDIR may be everyone's
        let us = fs().uid(root).or_else(|_| fs().uid(var_run)).ok();
        let mut tmp = within(tmpdir);
        tmp.retain(|path| {
            path.file_name().is_some_and(|name| {
                let sentinel = name.starts_with(&format!("{PKG}v"));
                let log = name.starts_with(&format!("{PKG}-")) && name.ends_with(".log");
                sentinel || log
            }) && us.is_none_or(|us| fs().uid(path).is_ok_and(|owner| owner == us))
        });

        let mut cache = within(root);
        cache.retain(|path| path != var_run);
        let (var_run, tmpdir) = (var_run.clone(), tmpdir.to_owned());
        Self { cache, run: within(&var_run), var_run, tmp, tmpdir }
    }

    fn all(&self) -> impl Iterator<Item = &Utf8PathBuf> {
        self.cache.iter().chain(&self.run).chain(&self.tmp)
    }

    #[must_use]
    fn list(&self, builders: &[String]) -> String {
        let Self { cache, var_run, run, tmpdir, tmp } = self;
        let paths = self.all().cloned().collect::<Vec<_>>();
        if paths.is_empty() && builders.is_empty() {
            return "Nothing to remove\n".to_owned();
        }

        let (sizes, _) = disk_usage(&paths);
        let sizes = sizes.into_iter().map(|(kib, _)| kib).collect::<Vec<_>>();
        let (of_cache, rest) = sizes.split_at(cache.len());
        let (of_run, rest) = rest.split_at(run.len());
        let (of_tmp, total) = rest.split_at(tmp.len());

        let mut text = "Would remove:\n".to_owned();
        let mut line = |kib: u64, what: &str| {
            text.push_str(&format!("{:>10}  {what}\n", human_size(kib)));
        };
        for (path, kib) in cache.iter().zip(of_cache) {
            line(*kib, path.as_str());
        }
        for (what, dir, paths, kibs) in
            [("sockets", var_run, run, of_run), ("sentinels and logs", tmpdir, tmp, of_tmp)]
        {
            if !paths.is_empty() {
                line(kibs.iter().sum(), &format!("{dir}: {} {what}", paths.len()));
            }
        }
        line(total.iter().sum(), "total");
        for name in builders {
            text.push_str(&format!("{:>10}  {name}, with its build cache\n", "builder"));
        }
        text
    }

    /// Goes on when something can't be removed, returning why
    #[must_use]
    fn remove(&self) -> Vec<String> {
        self.all()
            .filter_map(|path| {
                let removed = if fs().is_dir(path) && !fs().is_symlink(path) {
                    fs().remove_dir_all(path)
                } else {
                    fs().remove_file(path)
                };
                removed.err().map(|e| format!("{path}: {e}"))
            })
            .collect()
    }
}

/// How many results there are, how many are unusable, and why: with one of them, as an example
#[derive(Debug, Default, PartialEq, Eq)]
struct Checked {
    results: usize,
    unusable: usize,
    why: BTreeMap<String, (usize, Utf8PathBuf)>,
}

impl Green {
    /// Warns about results that would not get reused.
    async fn check_results(&self, results: &Utf8Path) {
        let Checked { results, unusable, why } = check_results(results).await;
        println!("{results} results checked, {unusable} unusable");
        if unusable == 0 {
            return;
        }
        let mut why = why.into_iter().collect::<Vec<_>>();
        why.sort_by_key(|(_, (count, _))| std::cmp::Reverse(*count));
        let mut text =
            format!("{unusable} of {results} results are unusable: they never get reused");
        for (why, (count, example)) in why.iter().take(REASONS) {
            text.push_str(&format!("\n  {count}: {why} (e.g. {example})"));
        }
        if let Some(more) = why.len().checked_sub(REASONS).filter(|more| *more != 0) {
            text.push_str(&format!("\n  and {more} other reasons"));
        }
        self.warn(&text);
    }
}

/// Reads all of every result, on all cores
async fn check_results(results: &Utf8Path) -> Checked {
    let within = |dir: &Utf8Path| fs().read_dir(dir).unwrap_or_default();
    let found = within(results)
        .iter()
        .flat_map(|bucket| within(bucket))
        .filter(|path| path.as_str().ends_with(".tar.zst"))
        .collect::<Vec<_>>();

    let cores = available_parallelism().map_or(1, NonZeroUsize::get);
    let mut checks = iter(found)
        .map(|src| async move {
            let check = async {
                let zst = fs().open(&src)?;
                let handle = Handle::current();
                spawn_blocking(move || handle.block_on(result::ensure_usable(zst)))
                    .await
                    .map_err(|e| anyhow!("BUG: checking did not finish: {e}"))?
            };
            let checked = check.await;
            (src, checked)
        })
        .buffer_unordered(cores);

    let mut all = Checked::default();
    while let Some((src, checked)) = checks.next().await {
        all.results += 1;
        if let Err(e) = checked {
            all.unusable += 1;
            all.why.entry(e.to_string()).or_insert_with(|| (0, src)).0 += 1;
        }
    }
    all
}

#[cfg(test)]
mod spring {
    use std::ffi::OsStr;

    use anyhow::Result;

    use super::{Checked, Kept, check_results, is_dry_run};
    use crate::{
        cache::result::stored_for_tests,
        dirs::Dirs,
        sys::{Fs, Sys, fake::FakeFs},
    };

    #[test_case::test_case(&["clean"] => Some(false))]
    #[test_case::test_case(&["clean", "--dry-run"] => Some(true))]
    #[test_case::test_case(&["clean", "-n"] => None)]
    #[test_case::test_case(&["clean", "--release"] => None)]
    #[test_case::test_case(&["clean", "--dry-run", "-p", "x"] => None)]
    #[test_case::test_case(&["-v", "clean"] => None)]
    fn wipes_only_when_asked_for_just_that(args: &[&str]) -> Option<bool> {
        is_dry_run(args.iter().map(OsStr::new))
    }

    fn dirs() -> Dirs {
        Dirs {
            results: "/cache/cargo-green/results".into(),
            cas: "/cache/cargo-green/cas".into(),
            unpacked: "/cache/cargo-green/unpacked".into(),
            picked: "/cache/cargo-green/picked".into(),
            stats: "/cache/cargo-green/stats".into(),
            answers: "/cache/cargo-green/answers".into(),
            buildkit: "/cache/cargo-green/buildkit".into(),
            debs: "/cache/cargo-green/debs".into(),
            var_run: "/run/cargo-green".into(),
            results_suffix: None,
        }
    }

    #[test]
    fn removes_what_is_ours_only() -> Result<()> {
        let fs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        assert_eq!(Kept::find(&dirs(), "/tmp".into()).list(&[]), "Nothing to remove\n");

        fs.file("/cache/cargo-green/results/33/out-3333333333333333.tar.zst", "x".repeat(5000));
        fs.file("/cache/cargo-green/unpacked/33/lib.rlib", "");
        fs.file("/cache/cargo-green/stats/33/out-3333333333333333.toml", "");
        fs.socket("/run/cargo-green/chitchat-1.sock");
        fs.file("/tmp/cargo-greenv0.28.0xabc-base.done", "");
        fs.file("/tmp/cargo-green-0123.log", "");

        let others = [
            "/cache/other/file",
            "/run/other.sock",
            "/tmp/cargo-green-notes.txt",
            "/tmp/cargo-green.abc/bin/cargo-green",
            "/tmp/cargo-greenv0.28.0-someone-elses.done",
        ];
        for other in others {
            fs.file(other, "");
        }
        fs.chown("/tmp/cargo-greenv0.28.0-someone-elses.done", 1001);
        // Not followed
        fs.symlink_dir("/cache/other".into(), "/cache/cargo-green/linked".into())?;

        let kept = Kept::find(&dirs(), "/tmp".into());
        let text = kept.list(&["supergreen".to_owned()]);
        for line in [
            "  /cache/cargo-green/results\n",
            "  /cache/cargo-green/unpacked\n",
            "  /run/cargo-green: 1 sockets\n",
            "  /tmp: 2 sentinels and logs\n",
            "   builder  supergreen, with its build cache\n",
        ] {
            assert!(text.contains(line), "{line:?} not in {text}");
        }
        assert!(fs.exists("/cache/cargo-green/results".into()), "only listed so far");

        assert_eq!(kept.remove(), [] as [String; 0]);
        assert_eq!(fs.written(), others);
        assert!(Kept::find(&dirs(), "/tmp".into()).all().next().is_none());
        Ok(())
    }

    #[test]
    fn sockets_under_the_cache_dir_count_once() {
        let fs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        let dirs = Dirs { var_run: "/cache/cargo-green/run".into(), ..dirs() };
        fs.socket("/cache/cargo-green/run/chitchat-1.sock");
        let kept = Kept::find(&dirs, "/tmp".into());
        assert_eq!((kept.cache.len(), kept.run.len()), (0, 1));
    }

    #[tokio::test]
    async fn bad_results_are_counted() -> Result<()> {
        let fs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        let dir = "/cache/cargo-green/results";
        assert_eq!(check_results(dir.into()).await, Checked::default());

        let good = stored_for_tests("/elsewhere.tar.zst").await?;
        fs.file(format!("{dir}/33/out-3333333333333333.tar.zst"), &good);
        fs.file(format!("{dir}/33/not-a-result"), "");
        let Checked { results, unusable, .. } = check_results(dir.into()).await;
        assert_eq!((results, unusable), (1, 0));

        for bucket in ["44", "55"] {
            fs.file(format!("{dir}/{bucket}/out-{bucket}.tar.zst"), "written by earlier versions");
        }
        let mut cut = good.clone();
        cut.truncate(good.len() / 2);
        fs.file(format!("{dir}/66/out-66.tar.zst"), cut);
        let Checked { results, unusable, why } = check_results(dir.into()).await;
        assert_eq!((results, unusable, why.len()), (4, 3, 2), "{why:?}");
        assert_eq!(why["Bad head: none"].0, 2);
        Ok(())
    }
}
