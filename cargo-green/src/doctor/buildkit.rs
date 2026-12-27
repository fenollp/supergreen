use std::{
    collections::{BTreeMap, BTreeSet},
    process::Stdio,
};

use anyhow::{Result, anyhow, bail, ensure};
use async_tar::Archive as TarArchive;
use camino::Utf8Path;
use tokio::io::BufReader;
use tokio_stream::StreamExt;

use crate::{
    build::Sent, buildctl::as_buildctl_build_arg, cache::result::unexpected_header_field, cmd::Cmd,
    containerfile::Containerfile, green::Green, md::BuildContext, stage::Stage,
};

pub(super) const IMAGE: &str = "docker.io/library/busybox:1.37";

/// Suffix of the stages a check builds: what [`Progress`] tells our own steps by.
pub(super) const OURS: &str = "0123456789abcdef";

/// A Containerfile as our builds start theirs, followed by `stages`.
#[must_use]
pub(super) fn ours(green: &Green, stages: &str) -> String {
    let mut containerfile = Containerfile::with_syntax(&green.syntax);
    containerfile.push(stages);
    containerfile.as_str().to_owned()
}

/// A Containerfile whose ARGs are all `stages`' own: without our global one
#[must_use]
pub(super) fn without_global_arg(green: &Green, stages: &str) -> String {
    format!("# syntax={}\n{stages}", green.syntax.noscheme())
}

/// What a build exported, file by file: mtime and contents.
/// A BTreeMap, not an IndexMap: compared and listed by name, whatever the tarball's order.
type Exported = BTreeMap<String, (u64, Vec<u8>)>;

/// Builds `target` of `containerfile` with `contexts`, the way a wrapper does (same runner and
/// flags, the tar exporter on STDOUT), and returns what got exported along with the progress.
pub(super) async fn build(
    green: &mut Green,
    containerfile: &str,
    target: &Stage,
    contexts: &[(Stage, &Utf8Path)],
    rewritten: bool,
) -> Result<(Exported, Progress)> {
    let (tarball, progress) = build_tarball(green, containerfile, target, contexts, false).await?;
    Ok((exported(&tarball, rewritten).await?, progress))
}

/// Same as [`build`], returning the tarball as the tar exporter wrote it. With `no_cache`, every
/// step runs again (as with the `repro` experiment).
pub(super) async fn build_tarball(
    green: &mut Green,
    containerfile: &str,
    target: &Stage,
    contexts: &[(Stage, &Utf8Path)],
    no_cache: bool,
) -> Result<(Vec<u8>, Progress)> {
    build_tarball_with(green, containerfile, target, contexts, no_cache, &[]).await
}

/// Same as [`build_tarball`], also passing these `--build-arg=VAR=VAL`s.
pub(super) async fn build_tarball_with(
    green: &mut Green,
    containerfile: &str,
    target: &Stage,
    contexts: &[(Stage, &Utf8Path)],
    no_cache: bool,
    build_args: &[String],
) -> Result<(Vec<u8>, Progress)> {
    green.experiment = if no_cache { vec!["repro".to_owned()] } else { vec![] };
    let contexts: BTreeSet<_> = contexts
        .iter()
        .map(|(name, uri)| BuildContext { name: name.clone(), uri: uri.to_path_buf() })
        .collect();

    let mut cmd = green.cmd()?;
    let sent = Sent::of(&green.computed.paths, containerfile)?;
    let out_dir = Some("/out".into());
    if green.runner.is_buildctl() {
        let (_call, _envs) = green.with_buildctl_args(
            &mut cmd,
            "-".into(),
            sent.dir(),
            target,
            &contexts,
            out_dir,
            None,
            false,
        );
        cmd.args(build_args.iter().map(|arg| as_buildctl_build_arg(arg)));
    } else {
        let (_call, _envs) = green.with_docker_args(
            &mut cmd,
            "-".into(),
            sent.dir(),
            target,
            &contexts,
            out_dir,
            None,
            false,
        );
        cmd.args(build_args); // Flags may follow the context's
    }
    let (tarball, stderr) = run(cmd).await?;
    Ok((tarball, Progress::of(&stderr)))
}

/// Same as [`build_tarball`], with `dir` as the filesystem context: only there do ADDs find local
/// files. Ours have none.
pub(super) async fn build_in(
    green: &Green,
    containerfile: &str,
    target: &Stage,
    dir: &Utf8Path,
) -> Result<Vec<u8>> {
    let mut cmd = green.cmd()?;
    let sent = Sent::of(&green.computed.paths, containerfile)?;
    if green.runner.is_buildctl() {
        // Same as below: buildctl builds for the daemon's platform, from images it has if any
        let (_call, _envs) = green.with_buildctl_args(
            &mut cmd,
            "-".into(),
            sent.dir(),
            target,
            &BTreeSet::new(),
            Some("/out".into()),
            None,
            false,
        );
        cmd.arg(format!("--local=context={dir}")); // Overrides the main context
    } else {
        cmd.args(["build", "--platform=local", "--pull=false", "--output=type=tar"]);
        cmd.arg(format!("--target={target}"));
        cmd.arg(format!("--file={}", sent.dir().join(Sent::FILE))).arg(dir);
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    Ok(run(cmd).await?.0)
}

/// What that build wrote: the tarball, and its log
async fn run(mut cmd: Cmd) -> Result<(Vec<u8>, String)> {
    let child = cmd.spawn()?;
    let out = child.wait_with_output().await?;
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        bail!("Build failed: {stderr}")
    }
    Ok((out.stdout, stderr))
}

/// Reads an exported tarball, checking each entry's header as results' if `rewritten`.
pub(super) async fn exported(tarball: &[u8], rewritten: bool) -> Result<Exported> {
    let mut exported = BTreeMap::new();
    let ar = TarArchive::new(BufReader::new(tarball));
    let mut entries = ar.entries()?;
    while let Some(entry) = entries.next().await {
        let mut f = entry?;
        let name = f.path()?.to_string_lossy().trim_end_matches('/').to_owned();
        if rewritten && let Some(field) = unexpected_header_field(f.header()) {
            bail!("Unexpected {field} in the tar header of {name}: {:?}", f.header())
        }
        let mtime = f.header().mtime()?;
        let mut data = vec![];
        tokio::io::AsyncReadExt::read_to_end(&mut f, &mut data).await?;
        let _ = exported.insert(name, (mtime, data));
    }
    Ok(exported)
}

/// How many steps of our own stages (named `*-{OURS}`) were cached, how many ran: as BuildKit's
/// plain progress (on STDERR, not a TTY) says.
#[derive(Debug, Default)]
pub(super) struct Progress {
    cached: u32,
    ran: u32,
    log: String,
}

impl Progress {
    #[must_use]
    pub(super) fn of(stderr: &str) -> Self {
        let suffix = format!("-{OURS}");
        let mut progress = Self { log: stderr.to_owned(), ..Self::default() };
        // BTreeSets, not IndexSets, yet only ever asked what they hold: either would do
        let mut vertices = BTreeSet::new(); // Their numbers: each's first line is its name
        let mut ours = BTreeSet::new();
        for line in stderr.lines() {
            let Some((num, rest)) = line.strip_prefix('#').and_then(|line| line.split_once(' '))
            else {
                continue;
            };
            let Ok(num) = num.parse::<u32>() else { continue };
            if vertices.insert(num) {
                // [stage-name i/n] INSTR (resolving FROM's image: always DONE, never CACHED)
                if let Some((stage, instr)) = rest.strip_prefix('[').and_then(|r| r.split_once(' '))
                    && stage.ends_with(&suffix)
                    && !instr.split_once("] ").is_some_and(|(_, i)| i.starts_with("FROM "))
                {
                    let _ = ours.insert(num);
                }
            } else if ours.contains(&num) {
                if rest == "CACHED" {
                    progress.cached += 1;
                } else if rest.starts_with("DONE ") {
                    progress.ran += 1;
                }
            }
        }
        progress
    }

    pub(super) fn some_ran(&self) -> Result<()> {
        let Self { cached, ran, log } = self;
        ensure!(*ran != 0, "no steps ran ({cached} cached), build log:\n{log}");
        Ok(())
    }

    pub(super) fn all_cached(&self) -> Result<()> {
        let Self { cached, ran, log } = self;
        ensure!(*ran == 0 && *cached != 0, "{ran} steps ran, {cached} cached, build log:\n{log}");
        Ok(())
    }
}

pub(super) fn mtimes(exported: &Exported) -> Vec<(&str, u64)> {
    exported.iter().map(|(name, (mtime, _))| (name.as_str(), *mtime)).collect()
}

pub(super) fn mtime_of(exported: &Exported, name: &str) -> Result<u64> {
    Ok(exported.get(name).ok_or_else(|| anyhow!("{name} wasn't exported: {exported:?}"))?.0)
}

pub(super) fn text_of(exported: &Exported, name: &str) -> Result<String> {
    let (_, data) = exported.get(name).ok_or_else(|| anyhow!("{name} wasn't exported"))?;
    Ok(String::from_utf8_lossy(data).into_owned())
}

#[cfg(test)]
mod busybox_in_the_machine {
    use super::Progress;

    #[test]
    fn progress_tells_our_steps_apart() {
        let stderr = "#1 [internal] load build definition
#1 DONE 0.0s
#2 [run-0123456789abcdef 1/2] FROM docker.io/library/busybox:1.37
#2 DONE 0.1s
#3 [run-0123456789abcdef 2/2] RUN true
#3 CACHED
#4 [out-0123456789abcdef 1/1] COPY --link /o /
#4 DONE 0.2s
";
        let Progress { cached, ran, log } = Progress::of(stderr);
        assert_eq!((cached, ran), (1, 1));
        assert_eq!(log, stderr);
    }
}
