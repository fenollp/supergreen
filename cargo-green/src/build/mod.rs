use std::{
    collections::BTreeSet,
    os::unix::process::ExitStatusExt,
    process::ExitStatus,
    time::{Duration, Instant},
};

use anyhow::{Error, Result, anyhow, bail};
use camino::Utf8Path;
use log::{info, warn};
use tokio::{
    self, join, spawn,
    sync::oneshot::{self},
    time::{error::Elapsed, timeout},
};

use crate::{
    cache::result::ResultWriter, cmd::Cmd, green::Green, md::BuildContext, retrier::Retrier,
    runner::Backend, stage::Stage, sys::builds,
};

mod call;
mod effects;
mod failures;
mod reuse;
mod sent;
mod stdio;
mod untar;

use self::stdio::{build_stderr, tee_stderr};
pub(crate) use self::{
    call::{Call, is_given},
    effects::Effects,
    failures::transient,
    sent::Sent,
};

pub(crate) const STDCOD: &str = "_";
pub(crate) const STDERR: &str = "2";
pub(crate) const STDOUT: &str = "1";

/// Value of BuildKit build-arg cf <https://reproducible-builds.org/docs/source-date-epoch>
pub(crate) const SOURCE_DATE_EPOCH: u64 = 8;

/// The call and env strings that were used, the build's `Effects`,
/// a writer for the result tarball, and the build outcome.
pub(crate) struct Built {
    pub(crate) call: String,
    pub(crate) envs: String,
    pub(crate) effects: Effects,
    pub(crate) result: Option<ResultWriter>,
    pub(crate) built: Result<()>,
}

impl Built {
    fn from_err(e: Error) -> Self {
        Self {
            call: "".to_owned(),
            envs: "".to_owned(),
            effects: Effects::default(),
            result: None,
            built: Err(e),
        }
    }

    fn failed(call: String, envs: String, e: Error) -> Self {
        Self { call, envs, ..Self::from_err(e) }
    }

    fn new(
        call: String,
        envs: String,
        effects: Effects,
        result: Option<ResultWriter>,
        built: Result<()>,
    ) -> Self {
        Self { call, envs, effects, result, built }
    }
}

impl Green {
    pub(crate) async fn build_cacheonly(
        &self,
        containerfile: &Utf8Path,
        target: &Stage,
    ) -> Result<()> {
        builds().build_cacheonly(self, containerfile, target).await
    }

    pub(crate) async fn real_build_cacheonly(
        &self,
        containerfile: &Utf8Path,
        target: &Stage,
    ) -> Result<()> {
        let contexts = [].into();
        // TODO: ^C handling that kills both builds (and retries)
        let (_tui, matched) = join!(
            self.build(containerfile, target, &contexts, None, None, true),
            self.build(containerfile, target, &contexts, None, None, false),
        );
        matched.built
    }

    pub(crate) async fn build_out(
        &self,
        containerfile: &Utf8Path,
        target: &Stage,
        contexts: &BTreeSet<BuildContext>,
        out_dir: &Utf8Path,
        result: Option<&Utf8Path>,
    ) -> Built {
        builds().build_out(self, containerfile, target, contexts, out_dir, result).await
    }

    pub(crate) async fn real_build_out(
        &self,
        containerfile: &Utf8Path,
        target: &Stage,
        contexts: &BTreeSet<BuildContext>,
        out_dir: &Utf8Path,
        result: Option<&Utf8Path>,
    ) -> Built {
        let tui = false;
        let (built, cached) = join!(biased;
            self.build(containerfile, target, contexts, Some((out_dir, result)), None, tui),
            async {
                let true = self.runner.is_buildkit() else { return Ok(()) };
                // Concurrently run same build just to export runner cache
                let true = self.cachebuildkit() else { return Ok(()) }; // TODO: drop experiment
                let Some(ref dirs) = self.computed.paths.dirs else { return Ok(()) };
                let Some(dst) = dirs.new_runner_cache(target)? else { return Ok(()) };
                self.build(containerfile, target, contexts, None, Some(&dst), tui).await.built
            }
        );
        if let (Err(e), true) = (cached, built.built.is_ok()) {
            warn!("troubles saving runner cache: {e}");
        }
        built
    }

    async fn build(
        &self,
        containerfile: &Utf8Path,
        target: &Stage,
        contexts: &BTreeSet<BuildContext>,
        out: Option<(&Utf8Path, Option<&Utf8Path>)>,
        export: Option<&Utf8Path>,
        tui: bool,
    ) -> Built {
        let backend = self.runner.backend().expect("build() called with Runner::None");
        let (call, built) = match backend {
            Backend::Nix => self.nix_build(containerfile, target, contexts, out).await,
            Backend::Bwrap => self.bwrap_build(containerfile, target, contexts, out).await,
            Backend::Buildx | Backend::Buildctl => {
                return self
                    .buildkit_build(containerfile, target, contexts, out, export, tui)
                    .await;
            }
        };
        match built {
            Err(e) => Built::failed(call, "".to_owned(), e),
            Ok((status, effects, result)) if !status.success() => {
                let (_, e) = effects.try_to_help(self);
                Built::new(call, "".to_owned(), effects, result, Err(e))
            }
            Ok((_, effects, result)) => Built::new(call, "".to_owned(), effects, result, Ok(())),
        }
    }

    /// Builds with BuildKit, through buildx or buildctl, retrying on transient errors
    async fn buildkit_build(
        &self,
        containerfile: &Utf8Path,
        target: &Stage,
        contexts: &BTreeSet<BuildContext>,
        out: Option<(&Utf8Path, Option<&Utf8Path>)>,
        export: Option<&Utf8Path>,
        tui: bool,
    ) -> Built {
        let out_dir = out.map(|(out_dir, _)| out_dir);
        let mut retrier = Retrier::with_max_attempts(5);
        loop {
            let mut cmd = match self.cmd() {
                Ok(cmd) => cmd,
                Err(e) => return Built::from_err(e),
            };
            let sent = match Sent::new(&self.computed.paths, containerfile) {
                Ok(sent) => sent,
                Err(e) => return Built::from_err(e),
            };
            let (call, envs) = if self.runner.is_buildctl() {
                self.with_buildctl_args(
                    &mut cmd,
                    containerfile,
                    sent.dir(),
                    target,
                    contexts,
                    out_dir,
                    export,
                    tui,
                )
            } else {
                self.with_docker_args(
                    &mut cmd,
                    containerfile,
                    sent.dir(),
                    target,
                    contexts,
                    out_dir,
                    export,
                    tui,
                )
            };

            let ran = self.run_build(cmd, &call, target, out, tui).await;
            let (status, effects, result) = match ran {
                Ok((status, effects, result)) => (status, effects, result),
                Err(mut e) => {
                    if let Some(again) = transient(e.to_string().lines()) {
                        if retrier.continues() {
                            retrier.backoff("build", again).await;
                            continue;
                        }
                        e = retrier.error(anyhow!("{e}\n{again}"));
                    }
                    return Built::failed(call, envs, e);
                }
            };

            // Something is very wrong here. Try to be helpful by logging some info about runner config:
            if !status.success() {
                let (retryme, mut e) = effects.try_to_help(self);
                if retryme {
                    if retrier.continues() {
                        retrier.backoff("build", e).await;
                        continue;
                    }
                    e = retrier.error(e);
                }
                return Built::new(call, envs, effects, result, Err(e));
            }

            return Built::new(call, envs, effects, result, Ok(()));
        }
    }

    async fn run_build(
        &self,
        mut cmd: Cmd,
        call: &str,
        target: &Stage,
        out: Option<(&Utf8Path, Option<&Utf8Path>)>,
        tui: bool,
    ) -> Result<(ExitStatus, Effects, Option<ResultWriter>)> {
        let start = Instant::now();
        let mut child = cmd.spawn().map_err(|e| anyhow!("Failed starting `{call}`: {e}"))?;

        let pid = child.id().unwrap_or_default();
        info!("Started as pid={pid} in {:?}", start.elapsed());

        let (tx_err, mut rx_err) = oneshot::channel();

        let (handles, tee_err) = if let Some((out_dir, result)) = out {
            let dbg_out = spawn({
                let target = target.to_owned();
                let (out_dir, result) = (out_dir.to_owned(), result.map(ToOwned::to_owned));
                let paths = self.computed.paths.to_owned();
                let stdout = child.stdout.take().expect("started");
                async move { paths.build_stdout(stdout, target, out_dir, result).await }
            });

            let dbg_err = spawn({
                let stderr = child.stderr.take().expect("started");
                let target = target.to_owned();
                async move { build_stderr(stderr, Some(tx_err), &target).await }
            });

            (Some((dbg_out, dbg_err)), None)
        } else if tui {
            (None, None) // stdio inherited
        } else {
            let tee_err = spawn({
                let stderr = child.stderr.take().expect("started");
                async move { tee_stderr(stderr).await }
            });

            (None, Some(tee_err))
        };

        // NOTE: storing STDOUT+STDERR within output stage,
        //   as `cargo` relies on messages given through STDERR.
        //     Reading stdio as it comes through via the runner's logging is indeed the faster solution,
        //   however, it appears non-deterministic (cargo 1.87). Or maybe it's only due
        //   to the runner clipping log output (see https://stackoverflow.com/a/75632518/1418165
        //   and https://github.com/moby/buildkit/pull/1754/files on how `--builder` may help).
        //   Also, the `rawjson` "progress mode" may be a simpler log-output to rely on. But then, what about `podman`?

        let (secs, res) = {
            let start = Instant::now();
            let res = child.wait().await;
            (start.elapsed(), res)
        };
        let status = res.map_err(|e| anyhow!("Failed calling `{call}`: {e}"))?;
        info!("build ran for {secs:?}");

        // NOTE:
        // * if call to rustc fails, stdcod file will exist but the build will complete.
        // * if the call doesn't fail, the file isn't created.
        // * if the build fails that's a bug, and no files will be outputed.

        const SOME_TIME: Duration = Duration::from_mins(30);

        let Some((dbg_out, dbg_err)) = handles else {
            let mut effects = Effects::default();
            let Some(tee_err) = tee_err else { return Ok((status, effects, None)) };
            let joined = timeout(SOME_TIME, tee_err).await;
            drop(child);
            match joined {
                Ok(Ok(err_buf)) => {
                    // Keep STDERR around so Effects::try_to_help can match on errors even for cacheonly
                    effects.stderr = err_buf.lines().map(ToOwned::to_owned).collect();
                }
                Ok(Err(e)) if e.is_cancelled() => bail!("BUG: stderr tee was cancelled: {e}"),
                Ok(Err(e)) => bail!("BUG: stderr tee panic'd or crashed: {e}"),
                Err(Elapsed { .. }) => bail!("BUG: build took longer than {SOME_TIME:?}"),
            }
            return Ok((status, effects, None));
        };
        let joined = join!(timeout(SOME_TIME, dbg_out), timeout(SOME_TIME, dbg_err));
        drop(child);

        // Catch possible runner inner error, now that it has finished running
        if let Ok(e) = rx_err.try_recv() {
            bail!("Runner {e}")
        }

        match joined {
            (Err(Elapsed { .. }), _) | (_, Err(Elapsed { .. })) => {
                bail!("BUG: build took longer than {SOME_TIME:?}")
            }
            (Ok(Err(e)), _) | (_, Ok(Err(e))) if e.is_cancelled() => {
                bail!("BUG: build was cancelled: {e}")
            }
            (Ok(Err(e)), _) | (_, Ok(Err(e))) => {
                bail!("BUG: build panic'd or crashed: {e}")
            }
            (Ok(Ok(Err(e))), _) => {
                bail!("Something went wrong (maybe retry?): {e}")
            }
            (Ok(Ok(Ok((errcode, mut effects, result)))), progress) => {
                if let Ok(Ok(Ok(progress))) = progress {
                    effects.progress = progress;
                }
                Ok((errcode.map(ExitStatus::from_raw).unwrap_or(status), effects, result))
            }
        }
    }
}
