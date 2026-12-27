use std::{
    collections::{BTreeSet, HashSet, VecDeque},
    os::unix::process::ExitStatusExt,
    process::{ExitStatus, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Error, Result, anyhow, bail};
use async_tar::{Archive as TarArchive, Entry as TarEntry, EntryType};
use camino::{Utf8Path, Utf8PathBuf};
use indexmap::IndexMap;
use log::{debug, info, warn};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader, copy, copy_buf, sink},
    join,
    process::ChildStderr,
    spawn,
    sync::oneshot::{self, Sender},
    time::{error::Elapsed, timeout},
};
use tokio_stream::StreamExt;

use crate::{
    PKG,
    cache::result::{
        self, Blocking, MD_TOML, ResultWriter, Seen, Tee, new_result, unexpected_header_field,
    },
    cmd::Cmd,
    dirs::{Paths, virtual_wroot},
    dotd::{env_dep, is_dotd},
    green::Green,
    md::{BuildContext, Change, ContextDir, DIESES, Md, MdId},
    progress::{self, Progress},
    proxies::{Proxies, any_run_has_network},
    rechrome,
    retrier::Retrier,
    stage::Stage,
    stats::{Missed, ReplayStats, human_size, ms_since},
    sys::{builds, cargo, fs},
    wrap::in_result,
};

pub(crate) const STDCOD: &str = "_";
pub(crate) const STDERR: &str = "2";
pub(crate) const STDOUT: &str = "1";

/// A build call's arguments, each along with what recipes show of it: what changes what gets
/// built, none of what's the host's (paths, caches, proxies, ...)
#[derive(Debug, Default)]
pub(crate) struct Call(Vec<(String, Option<String>)>);

impl Call {
    /// An argument recipes show as is
    pub(crate) fn shown(&mut self, arg: impl Into<String>) {
        let arg = arg.into();
        self.0.push((arg.clone(), Some(arg)));
    }

    /// An argument recipes show as `shown`
    pub(crate) fn shown_as(&mut self, arg: impl Into<String>, shown: &str) {
        self.0.push((arg.into(), Some(shown.to_owned())));
    }

    /// An argument recipes don't show
    pub(crate) fn hidden(&mut self, arg: impl Into<String>) {
        self.0.push((arg.into(), None));
    }

    pub(crate) fn args(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(arg, _)| arg.as_str())
    }

    /// The call as recipes show it, `program` first
    #[must_use]
    pub(crate) fn recipe(&self, program: &str) -> String {
        let shown = self.0.iter().filter_map(|(_, shown)| shown.as_deref());
        [program].into_iter().chain(shown).collect::<Vec<_>>().join(" ")
    }
}

#[test]
fn calls_show_only_what_recipes_show() {
    let mut call = Call::default();
    call.shown("build");
    call.hidden("--cache-from=type=registry,ref=r.io/x");
    call.shown("--build-arg=A=with spaces");
    call.shown_as("/run/cargo-green/sent", "-");
    let args: Vec<_> = call.args().collect();
    assert_eq!(
        args,
        [
            "build",
            "--cache-from=type=registry,ref=r.io/x",
            "--build-arg=A=with spaces",
            "/run/cargo-green/sent"
        ]
    );
    assert_eq!(call.recipe("docker"), "docker build --build-arg=A=with spaces -");
}

/// Whether a context is of results given in place of their recipes: recipes don't show these, as
/// the final path has the recipes
#[must_use]
pub(crate) fn is_given(name: &Stage) -> bool {
    let name = name.as_str();
    name.starts_with("out-") || name.starts_with("chunk-") || name == "unpacked"
}

/// Value of BuildKit build-arg cf <https://reproducible-builds.org/docs/source-date-epoch>
pub(crate) const SOURCE_DATE_EPOCH: u64 = 8;

impl Paths {
    /// Returns whether `target`'s result was extracted into `out_dir`.
    ///
    /// Results' dir may hold anything (others than us can write there): a bad result isn't worth
    /// stopping compilation for, whatever comes next builds it. A disk too full to extract it is.
    /// It gets removed whatever the failure: the next build with a runner stores it again.
    /// With `expected`: only a result of this recipe gets reused (results are named after theirs),
    /// then its Md gets written at the path given (for dependents to find). Without one of this
    /// recipe, the latest result of another one tells what changed. Without `expected`: the latest
    /// result gets reused.
    pub(crate) async fn reuse_out(
        &self,
        mdid: MdId,
        out_dir: &Utf8Path,
        expected: Option<(&Md, &Utf8Path)>,
    ) -> Result<bool> {
        let target = Stage::output(mdid);
        debug!("trying to reuse exported result for {target}");
        let Some(ref dirs) = self.dirs else { return Ok(false) };
        let src = match expected {
            Some((expected, _)) => dirs.result_of(&target, expected.recipe()),
            None => {
                let Some(latest) = dirs.results_of(&target).into_iter().next() else {
                    return Ok(false);
                };
                latest
            }
        };
        if !fs().exists(&src) {
            if let Some((expected, _)) = expected
                && let Some(latest) = dirs.results_of(&target).into_iter().next()
            {
                // Kept: going back to its recipe reuses it
                let stored = result::md_alone(&latest).ok();
                let why = self.missed(expected, stored.as_deref(), "recipe");
                info!("not reusing {latest}: {why}");
            }
            return Ok(false);
        }
        info!("reusing exported result {src}");
        result::still_wanted(&src);

        let start = Instant::now();
        let stamp = fs().stamp(&src).ok();
        let discard = |why: &Error| {
            warn!("discarding result {src}: {why}");
            let Some(stamp) = stamp else { return };
            let Err(e) = result::remove_same(&*fs(), &src, stamp) else { return };
            warn!("could not discard {src}: {e}");
        };
        let reused = match result::stream(&src) {
            Err(e) => Err(e),
            // Named after this recipe yet of another, as its head says (put there by something
            // else than us): its md.toml is then read only to say why
            Ok((head, _))
                if let Some((md, _)) = expected
                    && md.recipe_sha256() != Some(head.recipe) =>
            {
                let stored = result::md_alone(&src).ok();
                Err(self.missed(md, stored.as_deref(), "result's head"))
            }
            Ok((head, tar)) => {
                room_for(&src, head.size, out_dir).inspect_err(discard)?;
                self.extract_result(tar, &src, out_dir, expected).await
            }
        }
        .inspect_err(discard)
        .unwrap_or(false);

        if reused && let Some(chitchat) = self.chitchat() {
            let replay = ReplayStats {
                replaying_ms: ms_since(start),
                read_bytes: std::fs::metadata(&src).map(|m| m.len()).unwrap_or_default(),
            };
            if let Some(stats) = dirs.stats_of_result(&src) {
                chitchat.replayed(mdid, replay, &stats);
            }
        }

        Ok(reused)
    }

    async fn extract_result(
        &self,
        mut tar: impl AsyncRead + Unpin,
        src: &Utf8Path,
        out_dir: &Utf8Path,
        expected: Option<(&Md, &Utf8Path)>,
    ) -> Result<bool> {
        fs().create_dir_all(out_dir).map_err(|e| anyhow!("Failed to `mkdir -p {out_dir}`: {e}"))?;

        // NOTE: checks as it extracts: what comes out of a bad result gets replaced once it's built
        let untarred = self.untar_into(&mut tar, out_dir).await?;
        untarred.seen.ensure_sound()?;
        // Unread: the end of the archive. Reaching it checks all of the tarball against its head
        let _ = copy(&mut tar, &mut sink()).await.map_err(|e| anyhow!("Bad result: {e}"))?;
        let Untarred { cod, out, err, written, md, .. } = untarred;

        // Shouldn't happen: we're not caching build failures
        if let Some(code) = cod
            && code != 0
        {
            warn!("discarding failed result (exit code {code}): {src}");
            let _ = fs().remove_file(src);
            return Ok(false);
        }

        if let Some((expected, md_path)) = expected {
            // NOTE: what got extracted gets replaced once built
            let md = match md {
                Some(md) if expected.recipe_change(&md).is_none() => md,
                md => return Err(self.missed(expected, md.as_deref(), "md.toml")),
            };
            info!("opening (Watomic) Md {md_path}");
            fs().write_atomic(md_path, &md)
                .map_err(|e| anyhow!("Failed writing {md_path}: {e}"))?;
        }

        // Forward the wrapped rustc's stdio so cargo behaves as if it had run rustc itself.
        let _ = self.fwd_stdout(&out, None);
        let _ = self.fwd_stderr(&err, None);
        info!("reused {} files from {src}", written.len());
        Ok(true)
    }
}

impl Paths {
    /// The stored result, of `stored` md.toml, isn't of the `expected` recipe: says which part of
    /// it changed (`otherwise` when that can't be told).
    fn missed(&self, expected: &Md, stored: Option<&str>, otherwise: &str) -> Error {
        let change = (stored.and_then(|md| expected.recipe_change(md)))
            .unwrap_or_else(|| Change::Own(otherwise.to_owned()));
        let why = anyhow!("Result of another recipe, as {change} changed");
        if let Some(chitchat) = self.chitchat() {
            let (this, name) = (expected.this(), expected.name());
            chitchat.missed(Missed { this, name, change });
        }
        why
    }
}

/// Fails when `out_dir`'s disk can't take the `size` bytes `src` unpacks to: no use building
/// either, then. Quiet about failing to tell.
fn room_for(src: &Utf8Path, size: u64, out_dir: &Utf8Path) -> Result<()> {
    let _ = fs().create_dir_all(out_dir);
    let Ok(free) = fs().free_space(out_dir) else { return Ok(()) };
    if free < size {
        bail!(
            "Not enough disk space for {out_dir}: {free} free, {needs} needed to extract {src}",
            free = human_size(free >> 10),
            needs = human_size(size.div_ceil(1 << 10)),
        )
    }
    Ok(())
}

/// What came out of a TAR
#[derive(Default)]
struct Untarred {
    cod: Option<i32>,
    out: String,
    err: String,
    written: Vec<Utf8PathBuf>,
    entries_end: u64,
    seen: Seen,
    /// Our own entry
    md: Option<String>,
}

async fn read_entry<R: AsyncRead + Unpin>(
    f: &mut TarEntry<TarArchive<R>>,
    name: &Utf8Path,
) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf).await.map_err(|e| anyhow!("Failed unTARing {name}: {e}"))?;
    debug!("produced {}B {name}", buf.len());
    Ok(buf)
}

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
                let Some(ref dirs) = self.paths.dirs else { return Ok(()) };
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
        assert!(!self.runner.is_none(), "build() called with Runner::None");
        let out_dir = out.map(|(out_dir, _)| out_dir);

        let mut retrier = Retrier::with_max_attempts(5);
        loop {
            if !self.runner.is_buildkit() {
                let (call, built) = if self.runner.is_nix() {
                    self.nix_build(containerfile, target, contexts, out).await
                } else {
                    self.bwrap_build(containerfile, target, contexts, out).await
                };
                return match built {
                    Err(e) => Built::failed(call, "".to_owned(), e),
                    Ok((status, effects, result)) if !status.success() => {
                        let (_, e) = effects.try_to_help(self);
                        Built::new(call, "".to_owned(), effects, result, Err(e))
                    }
                    Ok((_, effects, result)) => {
                        Built::new(call, "".to_owned(), effects, result, Ok(()))
                    }
                };
            }

            let mut cmd = match self.cmd() {
                Ok(cmd) => cmd,
                Err(e) => return Built::from_err(e),
            };
            let sent = match Sent::new(&self.paths, containerfile) {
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

    /// The proxy settings for `RUN`s of this Containerfile: none unless one has network access
    pub(crate) fn run_proxies(&self, containerfile: &Utf8Path) -> Proxies {
        let remote = || self.env.remote_daemon(self.runner).ok().flatten();
        let has_network =
            || fs().read_to_string(containerfile).is_ok_and(|script| any_run_has_network(&script));
        if Proxies::from_env(&self.env).is_empty() || !has_network() {
            return Proxies::default();
        }
        Proxies::for_daemon(&self.env, remote().as_ref())
    }

    #[expect(clippy::too_many_arguments)]
    #[must_use]
    pub(crate) fn with_docker_args(
        &self,
        cmd: &mut Cmd,
        containerfile: &Utf8Path,
        sent: &Utf8Path,
        target: &Stage,
        contexts: &BTreeSet<BuildContext>,
        out_dir: Option<&Utf8Path>,
        export: Option<&Utf8Path>,
        tui: bool,
    ) -> (String, String) {
        //TODO: if allowing additional-build-arguments, deny: --build-arg=BUILDKIT_SYNTAX=
        let mut call = Call::default();
        call.shown("build");

        if self.repro() {
            call.hidden("--no-cache");
        }

        for img in self.cache.from_images.iter().chain(self.cache.images.iter()) {
            let img = img.noscheme();
            call.hidden(format!("--cache-from=type=registry,ref={img}"));
        }

        if !self.cache.to_images.is_empty() || !self.cache.images.is_empty() {
            let maxready = !self.builder.is_default();
            for img in self.cache.to_images.iter().chain(self.cache.images.iter()) {
                let img = img.noscheme();
                call.hidden(format!(
                    "--cache-to=type=registry,ref={img}{mode}{compression},ignore-error={ignore_error},{manifest}",

                    // ERROR: Cache export is not supported for the docker driver.
                    // Switch to a different driver, or turn on the containerd image store, and try again.
                    // Learn more at https://docs.docker.com/go/build-cache-backends/
                    mode = if maxready { ",mode=max" } else { "" },

                    // TODO? compression=zstd,force-compression=true
                    compression = "",

                    // Some registries reject manifest lists as caches: export an OCI image manifest.
                    // The default since BuildKit v0.21 (April 2025): set for older builders too.
                    // * <https://github.com/moby/buildkit/issues/2251>
                    // * <https://github.com/moby/buildkit/pull/3724>
                    // * <https://gitlab.com/gitlab-org/container-registry/-/issues/407>
                    manifest = "oci-mediatypes=true,image-manifest=true",

                    // TODO? if error when registry is unreachable, possible setting language: =1:my.org;0:some.org 1|0
                    ignore_error = "false",
                ));

                if maxready {
                    continue;
                }

                // TODO: include enough info for repro
                // => rustc shortcommit, ..?
                // Can buildx give list of all inputs? || short hash(dockerfile + call + envs)
                //TODO: include --target=platform in image tag, per: https://github.com/docker/buildx/discussions/1382
                call.shown(format!("--tag={img}:{target}"));

                if self.is_primary() {
                    // MAY tag >1 times
                    call.shown(format!("--tag={img}:latest"));
                }
            }
            if !maxready {
                call.shown("--build-arg=BUILDKIT_INLINE_CACHE=1"); // https://docs.docker.com/build/cache/backends/inline
                call.shown("--load"); //FIXME: this should not be needed
            }
        }

        if false {
            // TODO: https://docs.docker.com/build/attestations/
            call.shown("--provenance=mode=max");
            call.shown("--sbom=true");
        }
        //cmd.arg("--metadata-file=/tmp/meta.json"); => {"buildx.build.ref": "default/default/o5c4435yz6o6xxxhdvekx5lmn"}

        //TODO? --annotation=(PLATFORM=)KEY=VALUE

        // How downloads get there, not what they are
        for arg in self.run_proxies(containerfile).build_args() {
            call.hidden(arg);
        }

        if let Some(ref server) = self.base.dist_server {
            let server = server.as_str().trim_end_matches('/');
            call.hidden(format!("--build-arg={}={server}", RUSTUP_DIST_SERVER!()));
        }

        call.hidden("--platform=local");
        call.hidden("--pull=false");
        call.hidden(format!("--target={target}"));

        // // https://docs.github.com/en/packages/working-with-a-github-packages-registry/working-with-the-container-registry#labelling-container-images
        // cmd.arg(format!("--label=org.opencontainers.image.description={target}"));

        if out_dir.is_some() {
            call.shown_as("--output=type=tar", "--output=.");
        } else {
            // https://docs.docker.com/build/exporters/#cache-only-export
            call.shown_as("--output=type=cacheonly", "--output=.");
        }

        if let Some(dst) = export {
            call.hidden(self.builder.export_arg(dst));
        }
        if let Some(ref dirs) = self.paths.dirs
            && self.runner.is_buildkit()
            && self.cachebuildkit()
            && let Some(src) = dirs.runner_cache(target)
        {
            call.hidden(self.builder.import_arg(&src));
        }

        // cmd.arg("--build-arg=BUILDKIT_MULTI_PLATFORM=1"); // "deterministic output"? adds /linux_amd64/ to extracted cratesio

        // TODO: do without local Docker-compatible CLI
        // https://github.com/pyaillet/doggy
        // https://lib.rs/crates/bollard

        for BuildContext { name, uri } in contexts {
            let arg = format!("--build-context={name}={uri}");
            if is_given(name) {
                call.hidden(arg);
            } else {
                call.shown(arg);
            }
        }

        // Neither via STDIN (see Sent): the filesystem context is the dir of the file, empty but for it
        call.hidden(format!("--file={}", sent.join(Sent::FILE)));
        call.shown_as(sent.as_str(), "-");
        cmd.args(call.args());
        if out_dir.is_some() {
            cmd.stdout(Stdio::piped());
            cmd.stderr(Stdio::piped());
        } else if !tui {
            cmd.stderr(Stdio::piped()); // tee to Effects.stderr: to try_to_help
        }
        // else: BuildKit's ANSI progress UI

        let shown = cmd.show();
        let envs = cmd.envs_string(&self.runner.buildnoop_envs());
        if !tui {
            info!("Starting `{envs} {shown}` (of {containerfile})");
            if cmd.verbose {
                eprintln!("Starting `{envs} {shown}` (of {containerfile})");
            }
        }
        let call = call.recipe(&self.runner.to_string());

        (call, envs)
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
                let paths = self.paths.to_owned();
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
    fn try_to_help(&self, green: &Green) -> (bool, Error) {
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

/// A Containerfile as builds read it: without our `##` lines, in a dir of its own (gone once
/// dropped) that is also their filesystem context. Builds see no file from there: ours `ADD`
/// nor `COPY` none of the default context.
///
/// Not via STDIN: `buildx` then copies it into dirs of `$TMPDIR` (`dockerfile*`, `empty-dir*`) that
/// stay when it dies of a SIGHUP or a SIGPIPE (e.g. as its terminal closes, or as we stop first).
/// Ours go in [`crate::dirs::Dirs::var_run`] when we have it: per user, emptied at logout.
pub(crate) struct Sent(ContextDir);

impl Sent {
    pub(crate) const FILE: &str = "Containerfile";

    pub(crate) fn new(paths: &Paths, containerfile: &Utf8Path) -> Result<Self> {
        let script = fs()
            .read_to_string(containerfile)
            .map_err(|e| anyhow!("Failed reading {containerfile}: {e}"))?;
        Self::of(paths, &script)
    }

    pub(crate) fn of(paths: &Paths, script: &str) -> Result<Self> {
        let within = paths.dirs.as_ref().map_or_else(crate::dirs::tmp, |dirs| dirs.var_run.clone());
        let ctx = ContextDir::within(&within, "sent")?;
        let path = ctx.0.join(Self::FILE);
        let sent: String = script
            .lines()
            .filter(|line| !line.starts_with(DIESES))
            .flat_map(|line| [line, "\n"])
            .collect();
        // Same fs as ContextDir's
        std::fs::write(&path, sent).map_err(|e| anyhow!("Failed writing {path}: {e}"))?;
        Ok(Self(ctx))
    }

    #[must_use]
    pub(crate) fn dir(&self) -> &Utf8Path {
        &self.0.0
    }
}

impl Paths {
    /// Reads the tarball the runner exported
    pub(crate) async fn build_stdout<R: AsyncRead + Unpin>(
        &self,
        stdout: R,
        target: Stage,
        out_dir: Utf8PathBuf,
        result: Option<Utf8PathBuf>,
    ) -> Result<(Option<i32>, Effects, Option<ResultWriter>)> {
        // Let's not fail when we can't store results
        let compressing = result.and_then(|dst| {
            new_result(dst).unwrap_or_else(|e| {
                warn!("unable to create build result: {e}");
                None
            })
        });

        info!("reading TARed build output");
        let mut tar = Tee::new(BufReader::new(stdout), compressing);
        let untarred = self.untar_into(&mut tar, &out_dir).await;
        let _ = copy(&mut tar, &mut sink()).await; // drain what's left in the pipe, after the tarball
        let Untarred { cod, out, err, written, entries_end, .. } = untarred?;
        debug!("produced {target} {}B", tar.count());

        // NOTE: postponing emitting to cargo to after all writes to Md are completed
        // this way we ensure sibling concurrent processes may never miss Md data (such as .writes)
        let effects = Effects::from_stdio(self, &out, &err, written);

        if let Some(code) = cod
            && code != 0
        {
            warn!("discarding failed result since build failed with exit code {code}");
            return Ok((cod, effects, None));
        }

        tar.ensure_short_tail(entries_end)?;
        let result = tar.into_result(entries_end).unwrap_or_else(|e| {
            warn!("unable to create build results: {e}");
            None
        });

        Ok((cod, effects, result))
    }

    async fn untar_into<R: AsyncRead + Unpin>(
        &self,
        tar: R,
        out_dir: &Utf8Path,
    ) -> Result<Untarred> {
        let mut u = Untarred::default();

        info!("unTARing an archive");
        let ar = TarArchive::new(tar);
        let mut entries = ar.entries().map_err(|e| anyhow!("Failed reading TAR: {e}"))?;
        // Entries MUST be consumed in sequence
        while let Some(entry) = entries.next().await {
            let mut f = entry.map_err(|e| anyhow!("Failed streaming tarball: {e}"))?;
            let name = f.path().map_err(|e| anyhow!("Failed decoding TARed name: {e}"))?;
            let name: Utf8PathBuf = name.to_string_lossy().to_string().into();
            u.entries_end = result::entry_end(&mut f).await?;
            u.seen.entry(&name);

            let errf = |e| anyhow!("Corrupted result {name}: {e}");
            match name.as_str() {
                STDCOD => {
                    let buf = read_entry(&mut f, &name).await?;
                    u.cod = str::from_utf8(&buf).ok().and_then(|s| s.trim().parse().ok());
                }
                STDOUT => {
                    u.out = String::from_utf8(read_entry(&mut f, &name).await?).map_err(errf)?;
                }
                STDERR => {
                    u.err = String::from_utf8(read_entry(&mut f, &name).await?).map_err(errf)?;
                }
                MD_TOML => {
                    let buf = read_entry(&mut f, &name).await?;
                    u.md = Some(String::from_utf8(buf).map_err(errf)?);
                }
                _ => {
                    let stored = in_result(out_dir);
                    let false = stored.starts_with(&name) else { continue }; // The dirs leading there
                    let name = name.strip_prefix(&stored).unwrap_or(&name);
                    u.written.push(name.to_owned());
                    info!("creating (RW) {name:?}");
                    self.write_build_artifact(out_dir.join(name), &mut f).await?;
                }
            }
        }
        info!("rustc emitted {} files:", u.written.len());
        u.written.sort();
        Ok(u)
    }

    async fn write_build_artifact<R: AsyncRead + Unpin>(
        &self,
        fname: Utf8PathBuf,
        f: &mut TarEntry<TarArchive<R>>,
    ) -> Result<()> {
        let header = f.header();
        let mode = header.mode().map_err(|e| anyhow!("Corrupted result mode: {e}"))?;

        // Anything may be found in results' dir: this isn't worth a panic
        if let Some(field) = unexpected_header_field(header) {
            bail!("Unexpected {field} in the header of {fname}")
        }

        match header.entry_type() {
            EntryType::Regular if is_dotd(&fname) => {
                let buf = read_entry(f, &fname).await?;
                let buf = str::from_utf8(&buf).map_err(|e| anyhow!("Corrupted result .d: {e}"))?;

                // Avoid spurious recompilation when testing local code with eg. `snapbox`
                let buf = buf.replace(&env_dep(CARGO_RUSTC_CURRENT_DIR!(), virtual_wroot()), "");

                // NOTE: rewrite text here so cargo shows host paths and keeps the illusion
                // but really binaries (rlib, rmeta and such) cannot be modified.
                let buf = self.un_rewrite_str(&buf);

                info!("opening (Watomic) file {fname}");
                fs().write_atomic_bytes(&fname, &buf.into_bytes(), mode)
                    .map_err(|e| anyhow!("Failed writing unTARed {fname}: {e}"))?;
            }

            // Artifacts can be big: they go straight to disk
            EntryType::Regular => {
                info!("opening (Watomic) file {fname}");
                let errf = |e| anyhow!("Failed writing unTARed {fname}: {e}");
                let mut file = fs().atomic_writer(&fname, mode).map_err(errf)?;
                let mut chunks = BufReader::with_capacity(64 * 1024, f);
                let size = copy_buf(&mut chunks, &mut Blocking(&mut file)).await.map_err(errf)?;
                file.commit().map_err(errf)?;
                debug!("produced {size}B {fname}");
            }

            EntryType::Directory => {
                info!("creating path {fname}");
                fs().create_dir_all_mode(&fname, mode)
                    .map_err(|e| anyhow!("Failed `mkdir -p {fname}`: {e}"))?;
            }

            EntryType::Symlink => {
                info!("creating symlink {fname}");
                let name = f
                    .link_name()
                    .map_err(|e| anyhow!("Failed reading link name of {fname}: {e}"))?;
                let Some(name) = name else { bail!("Link name not present for {fname}") };
                let Some(name) = Utf8Path::from_path(&name) else {
                    bail!("Link name of {fname} is not UTF-8: {name:?}")
                };
                fs().symlink_file(name, &fname)
                    .map_err(|e| anyhow!("Failed `ln -s {name} {fname}`: {e}"))?;
            }

            entryty => bail!("BUG: unexpected entry type {entryty:?}"),
        }

        match fs().mode(&fname) {
            Err(e) => bail!("BUG: cannot get mode of just-written {fname}: {e}"),
            Ok(w) if w != mode => {
                bail!("BUG: mode of just-written {fname} doesn't match {mode:#o}: {w:#o}")
            }
            Ok(_) => Ok(()),
        }
    }
}

/// Logs the runner's progress, and reads from it how much of the build was already done.
async fn build_stderr(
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
async fn tee_stderr(stderr: ChildStderr) -> String {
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
struct FromStderr {
    stderr: Vec<String>,
    /// BTreeSet, not IndexSet: the order means nothing
    envs: BTreeSet<String>,
    /// BTreeSet, not IndexSet: the order means nothing
    libs: BTreeSet<String>,
}

impl Paths {
    #[must_use]
    fn fwd_stderr(&self, stderr: &str, badge: Option<&'static str>) -> FromStderr {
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
struct FromStdout {
    stdout: Vec<String>,
    /// An IndexMap, not a BTreeMap: these stay in the order build scripts printed them. A variable
    /// printed many times, with differing values, keeps its first place and its last value.
    rustc_envs: IndexMap<String, String>,
}

impl Paths {
    #[must_use]
    fn fwd_stdout(&self, stdout: &str, badge: Option<&'static str>) -> FromStdout {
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

/// Extract system packages that apt-satisfy wasn't able to install
#[must_use]
fn broken_packages<'a>(it: impl Iterator<Item = &'a str>) -> HashSet<&'a str> {
    it.filter_map(|line| line.split_once(" Depends: "))
        .map(|(_, rhs)| rhs)
        .filter_map(|line| line.split_once(" but it is not installable"))
        .map(|(lhs, _)| lhs)
        .collect()
}

#[test]
fn list_broken_packages() {
    let stderr = r#"
        #379 3.697 Building dependency tree...
        #379 3.807 Reading state information...
        #379 3.826 11 packages can be upgraded. Run 'apt list --upgradable' to see them.
        #379 3.827 + DEBIAN_FRONTEND=noninteractive xx-apt satisfy --no-install-recommends -y ca-certificates gcc libc6-dev libsqlite3-dev libssl-dev=3.5.5-1~deb13u2 pkg-config zlib1g-dev
        #379 3.837
        #379 3.837 WARNING: apt does not have a stable CLI interface. Use with caution in scripts.
        #379 3.837
        #379 3.840 Reading package lists...
        #379 4.169 Building dependency tree...
        #379 4.271 Reading state information...
        #379 4.323 Some packages could not be installed. This may mean that you have
        #379 4.323 requested an impossible situation or if you are using the unstable
        #379 4.323 distribution that some required packages have not yet been created
        #379 4.323 or been moved out of Incoming.
        #379 4.323 The following information may help to resolve the situation:
        #379 4.323
        #379 4.323 Unsatisfied dependencies:
        #379 4.388  satisfy:command-line : Depends: libssl-dev=3.5.5-1~deb13u2 but it is not installable
        #379 4.390 Error: Unable to correct problems, you have held broken packages.
"#;
    let pkgs = broken_packages(stderr.lines());
    assert_eq!(pkgs, ["libssl-dev=3.5.5-1~deb13u2"].into());
}

/// Somehow, GitHub Actions won't hide this secret
fn hide_credentials_on_rate_limit(msg: &mut String) {
    const LHS: &str = "toomanyrequests: You have reached your pull rate limit as '";
    const SEP: &str = "': ";
    const RHS: &str =
        ". You may increase the limit by upgrading. https://www.docker.com/increase-rate-limit";
    if let Some(("", rest)) = msg.split_once(LHS)
        && let Some((userpart, rest)) = rest.split_once(SEP)
        && let Some((secret, "")) = rest.split_once(RHS)
    {
        *msg = format!("{LHS}{userpart}{SEP}{}{RHS}", "*".repeat(secret.len()));
    }
}

#[test]
fn hide_credentials_from_final_log() {
    let mut msg = "toomanyrequests: You have reached your pull rate limit as 'hubuser': dckr_jti_tookeeeennn-H0jyHY3m7bYZruA=. You may increase the limit by upgrading. https://www.docker.com/increase-rate-limit".to_owned();
    hide_credentials_on_rate_limit(&mut msg);
    assert_eq!(
        msg,
        "toomanyrequests: You have reached your pull rate limit as 'hubuser': *************************************. You may increase the limit by upgrading. https://www.docker.com/increase-rate-limit"
    );
}

#[must_use]
pub(crate) fn transient<'a>(lines: impl Iterator<Item = &'a str>) -> Option<Error> {
    for line in lines {
        if registry_hiccup(line) {
            return Some(anyhow!("A registry is having a moment, trying again"));
        }
        if failed_downloading(line) {
            return Some(anyhow!(
                "Failed while downloading a crate's source code, please check your connection and try again"
            ));
        }
        if buildkit_interrupted(line) {
            return Some(anyhow!("Runner daemon was possibly restarted, please try again"));
        }
    }
    None
}

#[must_use]
#[expect(clippy::nonminimal_bool)]
fn failed_downloading(line: &str) -> bool {
    false
        || line.contains(" http2: server sent GOAWAY and closed the connection;")
        || line.contains(" http2: client connection force closed via ")
        || line.contains(" read: connection reset by peer")
        || line.contains(" failed to fetch remote ")
        || line.contains(" digest mismatch sha256:")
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

/// A registry answering 5xx (e.g. `502 Bad Gateway`) or `429 Too Many Requests`: worth retrying
#[must_use]
fn registry_hiccup(line: &str) -> bool {
    let Some((_, rest)) = line.split_once("unexpected status from ") else { return false };
    let Some((_, status)) = rest.rsplit_once(": ") else { return false };
    let code = status.split(' ').next().unwrap_or_default();
    code.len() == 3 && (code.starts_with('5') || code == "429") && code.parse::<u16>().is_ok()
}

#[must_use]
#[expect(clippy::nonminimal_bool)]
fn buildkit_interrupted(line: &str) -> bool {
    false
        || line.contains(" received prior goaway:")
        || line.contains("error reading from server: EOF")
}

#[cfg(test)]
mod third_times_the_charm {
    use super::{buildkit_interrupted, failed_downloading, transient};

    #[test]
    fn which_runner_errors_are_worth_retrying() {
        // As read from the first `ERROR: ` line of the runner's
        for e in [
            "Runner failed to build: failed to solve: failed to fetch remote https://codeberg.org/willempx/qair.git: git stderr:",
            "Runner digest mismatch sha256:08bed0bc69739d1f: sha256:0ceb97b7225c713c",
            "Runner failed to build: failed to receive status: rpc error: code = Unavailable desc = error reading from server: EOF",
        ] {
            assert!(transient(e.lines()).is_some(), "{e}");
        }
        let e = "Runner failed to build: failed to solve: ResourceExhausted: trying to send message larger than max (16939723 vs. 16777216)";
        assert!(transient(e.lines()).is_none());
    }

    #[test]
    fn download_failed() {
        let stderrs = vec![
            r#"
            I 26/04/28 16:27:29.393 N str-buf 3.0.3 c0a72a922652c7f1 ✖ #14 ERROR: digest mismatch sha256:08bed0bc69739d1f4e553a9cb1a4db848332274df4257efc036db17ad02b9f15: sha256:0ceb97b7225c713c2fd4db0153cb6b3cab244eb37900c3f634ed4d43310d8c34
            I 26/04/28 16:27:29.436 N str-buf 3.0.3 c0a72a922652c7f1 ✖ ------
            I 26/04/28 16:27:29.436 N str-buf 3.0.3 c0a72a922652c7f1 ✖  > [cratesio-str-buf-3.0.3 1/1] ADD --unpack --checksum=sha256:0ceb97b7225c713c2fd4db0153cb6b3cab244eb37900c3f634ed4d43310d8c34   https://static.crates.io/crates/str-buf/str-buf-3.0.3.crate /:
            I 26/04/28 16:27:29.436 N str-buf 3.0.3 c0a72a922652c7f1 ✖ ------
            I 26/04/28 16:27:29.437 N str-buf 3.0.3 c0a72a922652c7f1 ✖ ERROR: failed to build: failed to solve: digest mismatch sha256:08bed0bc69739d1f4e553a9cb1a4db848332274df4257efc036db17ad02b9f15: sha256:0ceb97b7225c713c2fd4db0153cb6b3cab244eb37900c3f634ed4d43310d8c34
            "#,
            r#"
            E 26/04/28 16:27:29.442 N str-buf 3.0.3 c0a72a922652c7f1 Error: Runner failed to build: failed to solve: digest mismatch sha256:08bed0bc69739d1f4e553a9cb1a4db848332274df4257efc036db17ad02b9f15: sha256:0ceb97b7225c713c2fd4db0153cb6b3cab244eb37900c3f634ed4d43310d8c34
            "#,
            r#"
            E 26/05/22 13:59:46.807 N zerovec 0.11.4 77b613567de82307 Error: Runner failed to build: failed to solve: Get "https://static.crates.io/crates/zerovec/zerovec-0.11.4.crate": http2: server sent GOAWAY and closed the connection; LastStreamID=289, ErrCode=NO_ERROR, debug="graceful shutdown"
            "#,
            r#"
            E 26/06/02 00:03:45.481 X semver 1.0.26 9fbca58694034ec8 Error: Runner failed to build: failed to solve: Get "https://static.crates.io/crates/semver/semver-1.0.26.crate": http2: server sent GOAWAY and closed the connection; LastStreamID=257, ErrCode=NO_ERROR, debug="graceful shutdown"
            "#,
            r#"
            Error: Runner failed to build: failed to solve: failed to fetch remote https://codeberg.org/willempx/qair.git: git stderr:
            "#,
            r#"
            ERROR: failed to build: failed to solve: Get "https://static.crates.io/crates/windows_x86_64_gnullvm/windows_x86_64_gnullvm-0.52.6.crate": http2: client connection force closed via ClientConn.Close
            "#,
            r#"
            ERROR: failed to build: failed to solve: Get "https://static.crates.io/crates/yoke-derive/yoke-derive-0.8.1.crate": read tcp 172.17.0.2:43654->151.101.162.137:443: read: connection reset by peer
            "#,
        ];
        for stderr in stderrs {
            assert!(stderr.lines().any(failed_downloading), "In: {stderr}");
        }
    }

    #[test]
    fn interrupted_runner() {
        let stderrs = vec![
            r#"
        > resolve image config for docker-image://docker.io/docker/dockerfile:1@sha256:2780b5c3bab67f1f76c781860de469442999ed1a0d7992a5efdf2cffc0e3d769:
        ------
        ERROR: failed to build: failed to receive status: rpc error: code = Unavailable desc = closing transport due to: connection error: desc = "error reading from server: EOF", received prior goaway: code: NO_ERROR, debug data: "graceful_stop"
        "#,
            r#"
        Error: Runner failed to build: failed to receive status: rpc error: code = Unavailable desc = error reading from server: EOF
        "#,
        ];
        for stderr in stderrs {
            assert!(stderr.lines().any(buildkit_interrupted), "In: {stderr}");
        }
    }
}

/// A build script's `rustc-env` sets an env var for its crate, with either syntax:
/// `cargo::` (Rust 1.77+) or `cargo:`. Only at the start of a line.
#[test]
fn rustc_env_instructions_set_env_vars_at_line_start() {
    for prefix in ["cargo:", "cargo::"] {
        let set = Paths::default().fwd_stdout(&format!("{prefix}rustc-env=A=b c"), Some("➤"));
        let set: Vec<_> = set.rustc_envs.into_iter().collect();
        assert_eq!(set, [("A".to_owned(), "b c".to_owned())], "{prefix}");
        let echoed = Paths::default().fwd_stdout(&format!("echo {prefix}rustc-env=A=b"), Some("➤"));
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

#[cfg(test)]
mod s_un_tarring {
    use anyhow::Result;
    use async_tar::Builder as TarBuilder;
    use camino::{Utf8Path, Utf8PathBuf};
    use ruzstd::encoding::{CompressionLevel, compress_to_vec};

    use crate::{
        build::{STDCOD, STDERR, STDOUT, Untarred},
        cache::{
            compressing::head::Head,
            result::{self, MD_TOML, header_for, stored_for_tests},
        },
        dirs::{Dirs, Paths},
        green::Green,
        md::{Md, MdId},
        stage::Stage,
        sys::{Fs, Sys, TAR_BLOCK, fake::FakeFs, fs},
    };

    #[tokio::test]
    async fn bad_results_fall_back_to_building() -> Result<()> {
        let fs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        let dirs = Dirs::faked();
        let mdid = MdId::from("3333333333333333");
        let src = dirs.result_of(&Stage::output(mdid), "c0ffee");
        let paths = Paths { dirs: Some(dirs), ..Default::default() };
        let out_dir = Utf8Path::new("/target/debug/deps");

        assert!(!paths.reuse_out(mdid, out_dir, None).await?, "nothing there");

        fs.file(&src, "nonsense");
        assert!(!paths.reuse_out(mdid, out_dir, None).await?, "not a result");
        assert_eq!(fs.written(), [] as [Utf8PathBuf; 0], "nothing extracted, bad result removed");

        // Can't write what it holds
        let _ = stored_for_tests(src.as_str()).await?;
        fs.readonly("/ro");
        assert!(!paths.reuse_out(mdid, "/ro".into(), None).await?);
        assert!(!fs.exists(&src));
        Ok(())
    }

    async fn extract(paths: &Paths, src: &Utf8Path, out_dir: &Utf8Path) -> Result<bool> {
        let (_, tar) = result::stream(src)?;
        paths.extract_result(tar, src, out_dir, None).await
    }

    #[tokio::test]
    async fn too_little_room_to_extract_fails() -> Result<()> {
        let fakefs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fakefs.clone(), ..Sys::fake() });
        let dirs = Dirs::faked();
        let mdid = MdId::from("3333333333333333");
        let src = dirs.result_of(&Stage::output(mdid), "c0ffee");
        let paths = Paths { dirs: Some(dirs), ..Default::default() };
        let out_dir = Utf8Path::new("/target/debug/deps");

        let tar = tarball(&[("1", ""), ("2", ""), (MD_TOML, "stamp = 3")]).await?;
        let mut zst = Head::of(&tar).frame();
        zst.extend_from_slice(&compress_to_vec(tar.as_slice(), CompressionLevel::Fastest));
        fakefs.file(&src, &zst);

        fakefs.free_space_left(tar.len() as u64 - 1);
        let e = paths.reuse_out(mdid, out_dir, None).await.unwrap_err().to_string();
        assert!(e.starts_with("Not enough disk space for /target/debug/deps: "), "{e}");
        assert!(e.ends_with(&format!(" needed to extract {src}")), "{e}");
        assert!(!fakefs.exists(&src));

        fakefs.file(&src, &zst);
        fakefs.free_space_left(tar.len() as u64);
        assert!(paths.reuse_out(mdid, out_dir, None).await?);
        Ok(())
    }

    #[tokio::test]
    async fn a_reused_result_gives_back_its_md_when_asked() -> Result<()> {
        let fakefs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fakefs.clone(), ..Sys::fake() });
        let dirs = Dirs::faked();
        let mdid = MdId::from("3333333333333333");
        let (out_dir, md_path) =
            (Utf8Path::new("/target/debug/deps"), mdid.path("/target/debug".into()));

        let mut md: Md = mdid.into();
        md.push_block(&Stage::output(mdid), "FROM rust AS x\nRUN rustc");
        md.set_recipe(&Green::default(), &[]);
        let recipe = md.recipe_sha256().expect("set");
        let src = dirs.result_of(&Stage::output(mdid), md.recipe());
        let paths = Paths { dirs: Some(dirs), ..Default::default() };
        let mut built = md.clone();
        built.writes.push("deps/libx-3333333333333333.rlib".into());
        let built = toml::to_string(&built)?;
        let stored = async |md_toml: &str| -> Result<()> {
            let tar = tarball(&[("1", ""), ("2", ""), (MD_TOML, md_toml)]).await?;
            let mut zst = Head { recipe, ..Head::of(&tar) }.frame();
            zst.extend_from_slice(&compress_to_vec(tar.as_slice(), CompressionLevel::Fastest));
            fakefs.file(&src, &zst);
            Ok(())
        };

        stored(&built).await?;
        assert!(paths.reuse_out(mdid, out_dir, None).await?);
        assert_eq!(fakefs.read(&md_path), None);
        assert!(paths.reuse_out(mdid, out_dir, Some((&md, &md_path))).await?);
        assert_eq!(fakefs.read(&md_path).as_deref(), Some(built.as_str()));
        Ok(())
    }

    #[tokio::test]
    async fn a_result_of_another_recipe_is_kept_unless_named_after_this_one() -> Result<()> {
        let fakefs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fakefs.clone(), ..Sys::fake() });
        let dirs = Dirs::faked();
        let mdid = MdId::from("3333333333333333");
        let (out_dir, md_path) =
            (Utf8Path::new("/target/debug/deps"), mdid.path("/target/debug".into()));

        let md_of = |run: &str| {
            let mut md: Md = mdid.into();
            md.push_block(&Stage::output(mdid), &format!("FROM rust AS x\nRUN {run}"));
            md.set_recipe(&Green::default(), &[]);
            md
        };
        let (old, md) = (md_of("rustc --old"), md_of("rustc --new"));
        let (src_old, src) = (
            dirs.result_of(&Stage::output(mdid), old.recipe()),
            dirs.result_of(&Stage::output(mdid), md.recipe()),
        );
        let paths = Paths { dirs: Some(dirs), ..Default::default() };

        let tar = tarball(&[("1", ""), ("2", ""), (MD_TOML, &toml::to_string(&old)?)]).await?;
        let compressed = compress_to_vec(tar.as_slice(), CompressionLevel::Fastest);
        let stored = |recipe: Option<[u8; 32]>| {
            let mut zst = Head { recipe: recipe.expect("set"), ..Head::of(&tar) }.frame();
            zst.extend_from_slice(&compressed);
            zst
        };

        fakefs.file(&src_old, stored(old.recipe_sha256()));
        assert!(!paths.reuse_out(mdid, out_dir, Some((&md, &md_path))).await?);
        assert_eq!(fakefs.read(&md_path), None, "no Md given back");
        assert!(fs().exists(&src_old), "kept, for going back to that recipe");

        // Named after this recipe, yet of another: told by its head, else by its md.toml
        for recipe in [old.recipe_sha256(), md.recipe_sha256()] {
            fakefs.file(&src, stored(recipe));
            assert!(!paths.reuse_out(mdid, out_dir, Some((&md, &md_path))).await?);
            assert_eq!(fakefs.read(&md_path), None, "no Md given back");
            assert!(!fs().exists(&src), "for this build's result to take its place");
        }
        Ok(())
    }

    async fn tarball(entries: &[(&str, &str)]) -> Result<Vec<u8>> {
        let mut w = TarBuilder::new(vec![]);
        for (fname, data) in entries {
            w.append(&header_for(fname, data.len())?, data.as_bytes()).await?;
        }
        w.finish().await?;
        Ok(w.into_inner().await?)
    }

    #[tokio::test]
    async fn only_sound_results_get_reused() -> Result<()> {
        let fakefs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fakefs.clone(), ..Sys::fake() });
        let src = Utf8Path::new("/results/out-3333333333333333.tar.zst");
        let out_dir = Utf8Path::new("/target/debug/deps");
        let paths = Paths::default();
        let headed = |head: Head, tar: &[u8]| {
            let mut zst = head.frame();
            zst.extend_from_slice(&compress_to_vec(tar, CompressionLevel::Fastest));
            zst
        };
        let zst = |tar: &[u8]| headed(Head::of(tar), tar);

        let good = [("1", "out"), ("2", "err"), ("deps/a.rmeta", "rmeta"), (MD_TOML, "stamp = 3")];
        let good_tar = tarball(&good).await?;
        let good_zst = zst(&good_tar);
        fakefs.file(src, &good_zst);
        assert!(extract(&paths, src, out_dir).await?);
        assert!(fakefs.written().contains(&out_dir.join("a.rmeta")));

        // Of a build script run's OUT_DIR: along with its package's dir
        let run =
            [("1", ""), ("2", ""), ("x-1111111111111111/out/gen.rs", "rs"), (MD_TOML, "stamp = 3")];
        fakefs.file(src, zst(&tarball(&run).await?));
        let run_dir = Utf8Path::new("/target/debug/build/x-1111111111111111/out");
        assert!(extract(&paths, src, run_dir).await?);
        assert!(fakefs.written().contains(&run_dir.join("gen.rs")));

        // A RUN that says nothing still writes its (empty) stdio files
        let silent = [("1", ""), ("2", ""), (MD_TOML, "stamp = 3")];
        fakefs.file(src, zst(&tarball(&silent).await?));
        assert!(extract(&paths, src, out_dir).await?);

        // Results get checked against their head
        let head = Head::of(&good_tar);
        let size = head.size;
        let headed = |head: Head| headed(head, &good_tar);

        let surprise = {
            let mut header = header_for("deps/a.rmeta", "rmeta".len())?;
            header.set_uid(1);
            header.set_cksum();
            let mut w = TarBuilder::new(vec![]);
            w.append(&header, b"rmeta".as_slice()).await?;
            w.finish().await?;
            w.into_inner().await?
        };

        for (bad, why) in [
            (b"nonsense".to_vec(), "Failed"),
            (compress_to_vec(good_tar.as_slice(), CompressionLevel::Fastest), "Bad head"),
            (zst(b"nonsense"), "Failed streaming"),
            // The earlier versions wrote the exporter's tarball as an entry
            (zst(&tarball(&[("result.tar", "tar"), (MD_TOML, "")]).await?), "Missing stdio"),
            (zst(&tarball(&good[..3]).await?), "Last entry"),
            (good_zst[..good_zst.len() - 8].to_vec(), "Failed streaming"),
            (zst(&surprise), "Unexpected uid"),
            (headed(Head { sha256: [0; 32], ..head.clone() }), "not the sha256:0000"),
            (headed(Head { size: size - 1, ..head.clone() }), "more than the"),
            (headed(Head { size: size + 1, ..head }), "bytes, not the"),
        ] {
            fakefs.file(src, bad);
            let e = extract(&paths, src, out_dir).await.expect_err(why).to_string();
            assert!(e.contains(why), "{why:?} not in {e:?}");
        }
        Ok(())
    }

    async fn result(crate_hash: &str, code: i32) -> Result<Vec<u8>> {
        let mut w = TarBuilder::new(vec![]);
        let artifact = format!("deps/libmycrate-{crate_hash}.rlib");
        for (fname, data) in [
            (artifact.as_str(), "rlib"),
            (STDOUT, &format!("out of {crate_hash}")),
            (STDERR, &format!("err of {crate_hash}")),
            (STDCOD, &format!("{code}")),
        ] {
            let header = header_for(fname, data.len())?;
            w.append(&header, data.as_bytes()).await?;
        }
        Ok(w.into_inner().await?)
    }

    #[tokio::test]
    async fn stdio_and_errcode_files_never_reach_host_disk() -> Result<()> {
        let fs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        let out_dir = Utf8Path::new("/target/debug/deps");
        fs.mkdir(out_dir);

        let paths = Paths::default();
        for (crate_hash, code) in [("1111111111111111", 0), ("2222222222222222", 1)] {
            let tarball = result(crate_hash, code).await?;
            let Untarred { cod, out, err, written, entries_end, .. } =
                paths.untar_into(tarball.as_slice(), out_dir).await?;
            assert_eq!(entries_end, (tarball.len() - 2 * TAR_BLOCK as usize) as u64);
            assert_eq!(cod, Some(code));
            assert_eq!(out, format!("out of {crate_hash}"));
            assert_eq!(err, format!("err of {crate_hash}"));
            assert_eq!(written, [Utf8PathBuf::from(format!("libmycrate-{crate_hash}.rlib"))]);
        }

        assert_eq!(
            fs.written(),
            [
                "/target/debug/deps/libmycrate-1111111111111111.rlib",
                "/target/debug/deps/libmycrate-2222222222222222.rlib",
            ]
        );
        Ok(())
    }
}

#[cfg(test)]
mod build_stdout_for_all {
    use proptest::prelude::*;

    use super::Effects;
    use crate::dirs::Paths;

    fn stdout(out: &str) -> Effects {
        Effects::from_stdio(&Paths::default(), out, "", vec![])
    }

    proptest! {
        #[test]
        fn rustc_env_instructions_set_env_vars_at_line_start(var in "[A-Z_][A-Z0-9_]{0,10}", val in "[!-~]([ -~]{0,20}[!-~])?") {
            for prefix in ["cargo:", "cargo::"] {
                let set = stdout(&format!("{prefix}rustc-env={var}={val}"));
                prop_assert_eq!(set.rustc_envs.into_iter().collect::<Vec<_>>(), vec![(var.clone(), val.clone())]);
                let echoed = stdout(&format!("echo {prefix}rustc-env={var}={val}"));
                prop_assert!(echoed.rustc_envs.is_empty());
            }
        }
    }
}

#[cfg(test)]
mod docker_args {
    use camino::Utf8Path;

    use crate::{
        build::Sent,
        builder::{Builder, Driver},
        cache::Cache,
        cmd::Cmd,
        dirs::{Dirs, Paths},
        green::Green,
        md::{BuildContext, ContextDir},
        redact::Vars,
        runner::Runner,
        stage::Stage,
        sys::{Sys, fake::FakeFs},
    };

    /// The full call, then what the recipe shows of it (both `(call, envs)`).
    fn args(green: &Green, out_dir: bool, export: bool) -> String {
        let mut cmd = Cmd::fake("/usr/bin/docker");
        let contexts = [
            BuildContext {
                name: Stage::new("cwd-0000000000000001"),
                uri: "/home/u/mycrate".into(),
            },
            BuildContext { name: Stage::new("cwd-0000000000000002"), uri: "/home/u/other".into() },
        ]
        .into();
        let target = Stage::output(1_u64.into());
        let (call, envs) = green.with_docker_args(
            &mut cmd,
            Utf8Path::new("/x.Dockerfile"),
            Utf8Path::new("/run/cargo-green/sent"),
            &target,
            &contexts,
            out_dir.then_some(Utf8Path::new("/home/u/mycrate/target/debug/deps")),
            export.then_some(Utf8Path::new("/cache/out-0000000000000001")),
            false,
        );
        format!("{}\n{call}\n{envs}\n", cmd.show().replace(' ', "\n  "))
    }

    fn images(names: &[&str]) -> Vec<crate::image_uri::ImageUri> {
        names.iter().map(|n| format!("docker-image://{n}").try_into().unwrap()).collect()
    }

    /// The password shows in none of what gets logged nor written
    #[test]
    fn with_proxies() {
        let fs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        let env = [(https_proxy!(), "http://me:pw@p:3128"), (NO_PROXY!(), "a, .b")].into();
        let mut green = Green { env, runner: Runner::Docker, ..Default::default() };
        let shown = |green: &Green, script: &str| {
            fs.file("/x.Dockerfile", script);
            args(green, true, false).replace("\n  ", " ")
        };

        let closed = shown(&green, "FROM a\nRUN --network=none \\\n  true\n");
        assert!(!closed.contains("--build-arg"), "{closed}");

        let open = shown(&green, "FROM a\nRUN \\\n  true\n");
        let (full, recipe) = open.split_once('\n').unwrap();
        let proxies = "--build-arg=NO_PROXY=a,.b --build-arg=https_proxy=http://me:***@p:3128";
        assert!(full.contains(proxies), "{full}");
        assert!(!recipe.to_lowercase().contains("proxy"), "{recipe}");

        green.env = Vars::from([(DOCKER_HOST!(), "ssh://me@h"), (https_proxy!(), "http://p:3128")]);
        let far = shown(&green, "FROM a\nRUN \\\n  true\n");
        assert!(!far.contains("--build-arg"), "{far}");
    }

    #[test]
    fn with_a_rustup_mirror() {
        let _guard = Sys::install(Sys::fake());
        let mut green = Green::default();
        green.base.dist_server = Some("https://rsproxy.cn".parse().unwrap());
        assert_snapshots_eq!(
            args(&green, true, false),
            snapbox::str![[r#"
/usr/bin/docker
  build
  --build-arg=RUSTUP_DIST_SERVER=https://rsproxy.cn
  --platform=local
  --pull=false
  --target=out-0000000000000001
  --output=type=tar
  --build-context=cwd-0000000000000001=/home/u/mycrate
  --build-context=cwd-0000000000000002=/home/u/other
  --file=/run/cargo-green/sent/Containerfile
  /run/cargo-green/sent
docker build --output=. --build-context=cwd-0000000000000001=/home/u/mycrate --build-context=cwd-0000000000000002=/home/u/other -


"#]]
        );
    }

    /// What builds read: no `##` line, in a dir gone once done with
    #[test]
    fn sent_without_our_lines() {
        let tmp = ContextDir::new("test-sent").unwrap();
        let paths = Paths {
            dirs: Some(Dirs { var_run: tmp.0.clone(), ..Dirs::faked() }),
            ..Default::default()
        };
        let sent = Sent::of(&paths, "# syntax=s\n## md\nFROM a\n## more\nRUN b\n").unwrap();
        let dir = sent.dir().to_owned();
        assert!(dir.starts_with(&tmp.0), "{dir}");
        let read = std::fs::read_to_string(dir.join(Sent::FILE)).unwrap();
        assert_eq!(read, "# syntax=s\nFROM a\nRUN b\n");
        drop(sent);
        assert!(!dir.exists(), "{dir}");
    }

    #[test]
    fn by_default() {
        let _guard = Sys::install(Sys::fake());
        assert_snapshots_eq!(
            args(&Green::default(), true, false),
            snapbox::str![[r#"
/usr/bin/docker
  build
  --platform=local
  --pull=false
  --target=out-0000000000000001
  --output=type=tar
  --build-context=cwd-0000000000000001=/home/u/mycrate
  --build-context=cwd-0000000000000002=/home/u/other
  --file=/run/cargo-green/sent/Containerfile
  /run/cargo-green/sent
docker build --output=. --build-context=cwd-0000000000000001=/home/u/mycrate --build-context=cwd-0000000000000002=/home/u/other -


"#]]
        );
    }

    #[test]
    fn cache_images_with_the_docker_driver() {
        let _guard = Sys::install(Sys::fake());
        let green = Green {
            cache: Cache {
                from_images: images(&["r.io/from"]),
                to_images: images(&["r.io/to"]),
                images: images(&["r.io/both"]),
            },
            env: [("CARGO_PRIMARY_PACKAGE", "1")].into(),
            ..Default::default()
        };
        assert_snapshots_eq!(
            args(&green, true, false),
            snapbox::str![[r#"
/usr/bin/docker
  build
  --cache-from=type=registry,ref=r.io/from
  --cache-from=type=registry,ref=r.io/both
  --cache-to=type=registry,ref=r.io/to,ignore-error=false,oci-mediatypes=true,image-manifest=true
  --tag=r.io/to:out-0000000000000001
  --tag=r.io/to:latest
  --cache-to=type=registry,ref=r.io/both,ignore-error=false,oci-mediatypes=true,image-manifest=true
  --tag=r.io/both:out-0000000000000001
  --tag=r.io/both:latest
  --build-arg=BUILDKIT_INLINE_CACHE=1
  --load
  --platform=local
  --pull=false
  --target=out-0000000000000001
  --output=type=tar
  --build-context=cwd-0000000000000001=/home/u/mycrate
  --build-context=cwd-0000000000000002=/home/u/other
  --file=/run/cargo-green/sent/Containerfile
  /run/cargo-green/sent
docker build --tag=r.io/to:out-0000000000000001 --tag=r.io/to:latest --tag=r.io/both:out-0000000000000001 --tag=r.io/both:latest --build-arg=BUILDKIT_INLINE_CACHE=1 --load --output=. --build-context=cwd-0000000000000001=/home/u/mycrate --build-context=cwd-0000000000000002=/home/u/other -


"#]]
        );
    }

    #[test]
    fn cache_images_with_another_driver() {
        let _guard = Sys::install(Sys::fake());
        let green = Green {
            builder: Builder { driver: Some(Driver::DockerContainer), ..Default::default() },
            cache: Cache { images: images(&["r.io/both"]), ..Default::default() },
            ..Default::default()
        };
        assert_snapshots_eq!(
            args(&green, true, false),
            snapbox::str![[r#"
/usr/bin/docker
  build
  --cache-from=type=registry,ref=r.io/both
  --cache-to=type=registry,ref=r.io/both,mode=max,ignore-error=false,oci-mediatypes=true,image-manifest=true
  --platform=local
  --pull=false
  --target=out-0000000000000001
  --output=type=tar
  --build-context=cwd-0000000000000001=/home/u/mycrate
  --build-context=cwd-0000000000000002=/home/u/other
  --file=/run/cargo-green/sent/Containerfile
  /run/cargo-green/sent
docker build --output=. --build-context=cwd-0000000000000001=/home/u/mycrate --build-context=cwd-0000000000000002=/home/u/other -


"#]]
        );
    }

    #[test]
    fn repro_cacheonly_and_local_cache() {
        let fs = FakeFs::new();
        fs.file("/cache/out-0000000000000001/index.json", "{}");
        let _guard = Sys::install(Sys { fs, ..Sys::fake() });
        let green = Green {
            experiment: vec!["repro".into(), "cachebuildkit".into()],
            builder: Builder { driver: Some(Driver::DockerContainer), ..Default::default() },
            paths: Paths {
                dirs: Some(Dirs {
                    results: "/results".into(),
                    cas: "/cas".into(),
                    unpacked: "/unpacked".into(),
                    picked: "/picked".into(),
                    stats: "/stats".into(),
                    answers: "/answers".into(),
                    debs: "/debs".into(),
                    buildkit: "/cache".into(),
                    var_run: "/run".into(),
                    results_suffix: None,
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_snapshots_eq!(
            args(&green, false, true),
            snapbox::str![[r#"
/usr/bin/docker
  build
  --no-cache
  --platform=local
  --pull=false
  --target=out-0000000000000001
  --output=type=cacheonly
  --cache-to=type=local,dest=/cache/out-0000000000000001,ignore-error=true,mode=max,oci-mediatypes=true,image-manifest=true,compression=gzip,compression-level=0,force-compression=false
  --build-context=cwd-0000000000000001=/home/u/mycrate
  --build-context=cwd-0000000000000002=/home/u/other
  --file=/run/cargo-green/sent/Containerfile
  /run/cargo-green/sent
docker build --output=. --build-context=cwd-0000000000000001=/home/u/mycrate --build-context=cwd-0000000000000002=/home/u/other -


"#]]
        );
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
