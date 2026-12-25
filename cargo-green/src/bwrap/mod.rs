//! The `bwrap` runner: builds the stages we write with bubblewrap, right on the host.
//!
//! No daemon: each stage's files are a stack of directories, its image's root filesystem (pulled
//! from its registry, see [`registry`]) at the bottom and a directory per stage above, which RUNs
//! write to through an overlay mount, as uid 0 in a user namespace. Same base image, same
//! commands, same paths as with BuildKit: so the same bits, linked outputs included. RUNs that
//! BuildKit gives network access to (e.g. the base's `apt-get` and `rustup-init`) get it too.
//!
//! Stages are kept, under `$XDG_CACHE_HOME/cargo-green/bwrap`, named after what they're made of
//! (as BuildKit's cache keys are): what they read of build contexts (e.g. a local crate's files)
//! is hashed by contents.
//! What a target's out stage holds is handed over as the tar exporter would (see [`crate::ustar`]).

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::Write as _,
    fs::File,
    io::Cursor,
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    process::{ExitStatus, Stdio},
};

use anyhow::{Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use log::{info, warn};
use rustix::fs::{FlockOperation, flock};
use tokio::process::Command;

use crate::{
    build::Effects,
    cache::result::{self, ResultWriter},
    dialect::{Instr, Mount, ParsedStage, expand, global_args, parse},
    ext::sha256_hex,
    green::Green,
    md::BuildContext,
    registry::{self, Image},
    stage::Stage,
    ustar::{self, Entry},
};

/// Changes whenever what stages are made of changes meaning
const KEYS_VERSION: &str = "1";

/// What a RUN gets as `$SHELL` unless a `SHELL` says otherwise
const DEFAULT_SHELL: [&str; 2] = ["/bin/sh", "-c"];

/// A stage's files and settings
#[derive(Clone, Debug)]
struct Built {
    /// Bottom first
    layers: Vec<Utf8PathBuf>,
    env: BTreeMap<String, String>,
    shell: Vec<String>,
    workdir: String,
    /// What it's made of
    key: String,
}

/// An exclusive lock, held until dropped
pub(crate) async fn locked(path: &Utf8Path) -> Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| anyhow!("Failed `mkdir -p {dir}`: {e}"))?;
    }
    let f = File::create(path).map_err(|e| anyhow!("Failed creating {path}: {e}"))?;
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        flock(&f, FlockOperation::LockExclusive)
            .map_err(|e| anyhow!("Failed locking {path}: {e}"))?;
        Ok(f)
    })
    .await?
}

/// `rm -rf`, even of what overlayfs left unwritable (its work dirs)
pub(crate) async fn rm_rf(path: &Utf8Path) -> Result<()> {
    if std::fs::symlink_metadata(path).is_err() {
        return Ok(());
    }
    if std::fs::remove_dir_all(path).is_ok() || std::fs::remove_file(path).is_ok() {
        return Ok(());
    }
    let _ = Command::new("chmod").arg("-R").arg("u+rwX").arg(path).status().await;
    std::fs::remove_dir_all(path)
        .or_else(|_| std::fs::remove_file(path))
        .map_err(|e| anyhow!("Failed `rm -rf {path}`: {e}"))
}

impl Green {
    /// The runner's `bwrap` or, for the nix runner (which resolves OS packages with it, as its
    /// builds have no network): `bwrap` from `$PATH`, else Nixpkgs'
    async fn bwrap_executable(&self) -> Result<Utf8PathBuf> {
        if !self.runner.is_nix() {
            return Ok(self.runner.executable()?.to_owned());
        }
        if let Ok(bwrap) = which::which("bwrap") {
            return bwrap.try_into().map_err(|e| anyhow!("Path to bwrap is not utf-8: {e}"));
        }
        let path = self.nix_build_expr("(import nixpkgs { }).bubblewrap").await?;
        Ok(path.join("bin/bwrap"))
    }

    /// Builds `target`, then hands what it exports over as the tar exporter would.
    pub(crate) async fn bwrap_build(
        &self,
        containerfile: &Utf8Path,
        target: &Stage,
        contexts: &BTreeSet<BuildContext>,
        out: Option<(&Utf8Path, Option<&Utf8Path>)>,
    ) -> (String, Result<(ExitStatus, Effects, Option<ResultWriter>)>) {
        let call = format!("bwrap: {target} of {containerfile}");
        let built = async {
            let Some(dirs) = &self.paths.dirs else { bail!("No cache dir: no valid $HOME") };
            let Some(cache) = dirs.results.parent() else { bail!("No cache dir") };
            let bwrap = self.bwrap_executable().await?;

            let txt = std::fs::read_to_string(containerfile)
                .map_err(|e| anyhow!("Failed reading {containerfile}: {e}"))?;
            let (contexts, results) = unpacked_results(&cache.join("bwrap"), contexts).await?;
            let mut b = Builder {
                bwrap,
                stages: parse(&txt)?,
                args: global_args(&txt),
                contexts: &contexts,
                mirrors: &self.registry_mirrors,
                root: cache.join("bwrap"),
                built: HashMap::new(),
                target: target.to_string(),
                results,
            };
            let tar = b
                .export()
                .await
                .map_err(|e| anyhow!("Unable to build {target} with bwrap: {e}"))?;

            let built = ExitStatus::from_raw(0);
            let Some((out_dir, result)) = out else { return Ok((built, Effects::default(), None)) };
            let (cod, effects, result) = self
                .paths
                .build_stdout(
                    Cursor::new(tar),
                    target.to_owned(),
                    out_dir.to_owned(),
                    result.map(ToOwned::to_owned),
                )
                .await?;
            Ok((cod.map(ExitStatus::from_raw).unwrap_or(built), effects, result))
        };
        let built = built.await;
        (call, built)
    }
}

struct Builder<'a> {
    bwrap: Utf8PathBuf,
    stages: HashMap<String, ParsedStage>,
    /// Values of global `ARG`s
    args: BTreeMap<String, String>,
    contexts: &'a BTreeSet<BuildContext>,
    /// Docker Hub's, to pull its images from
    mirrors: &'a [String],
    /// Where stages and images are kept
    root: Utf8PathBuf,
    built: HashMap<String, Built>,
    target: String,
    /// Of contexts that are results: what keys them, their file's name (see [`unpacked_results`])
    results: HashMap<String, String>,
}

impl Builder<'_> {
    fn stage(&self, name: &str) -> Result<&ParsedStage> {
        self.stages.get(name).ok_or_else(|| anyhow!("No stage {name:?} in Containerfile"))
    }

    fn context(&self, name: &str) -> Option<&BuildContext> {
        self.contexts.iter().find(|c| c.name.as_str() == name)
    }

    /// Stages `name` reads from, by name
    fn deps(&self, name: &str) -> Result<Vec<String>> {
        let stage = self.stage(name)?;
        let mut deps = vec![];
        if self.stages.contains_key(&stage.from) {
            deps.push(stage.from.clone());
        }
        for instr in &stage.instrs {
            match instr {
                Instr::Run { mounts, .. } => {
                    deps.extend(mounts.iter().map(|m| m.from.clone()));
                }
                Instr::Copy { flags, .. } => {
                    deps.extend(
                        flags.iter().filter_map(|f| f.strip_prefix("--from=")).map(Into::into),
                    );
                }
                _ => {}
            }
        }
        Ok(deps.into_iter().filter(|d| self.context(d).is_none()).collect())
    }

    /// Stages to build, in an order where each comes after what it reads from
    fn order(&self) -> Result<Vec<String>> {
        let mut order = vec![];
        let mut seen = BTreeSet::new();
        let mut stack = vec![(self.target.clone(), false)];
        while let Some((name, expanded)) = stack.pop() {
            if expanded {
                order.push(name);
                continue;
            }
            if !seen.insert(name.clone()) {
                continue;
            }
            stack.push((name.clone(), true));
            for dep in self.deps(&name)?.into_iter().rev() {
                if !seen.contains(&dep) {
                    stack.push((dep, false));
                }
            }
        }
        Ok(order)
    }

    /// The target's files, as the tar exporter gives them
    async fn export(&mut self) -> Result<Vec<u8>> {
        for name in self.order()? {
            let built = self.build(&name).await?;
            let _ = self.built.insert(name, built);
        }
        let Built { layers, .. } = &self.built[&self.target];
        let [layer] = layers.as_slice() else {
            bail!("Unsupported target {}: not FROM scratch", self.target)
        };
        tarball(layer)
    }

    /// What a stage is made of: its instructions, its parent's and its sources' keys, and the
    /// contents of what it reads of build contexts (e.g. a local crate's files)
    fn key(&self, name: &str, parent: &str) -> Result<String> {
        let stage = self.stage(name)?;
        let mut what = format!("{KEYS_VERSION}\n{parent}\n{:?}\n{:?}\n", self.args, stage.instrs);
        for instr in &stage.instrs {
            let froms: Vec<(&str, Option<&str>)> = match instr {
                Instr::Run { mounts, .. } => {
                    mounts.iter().map(|m| (m.from.as_str(), m.source.as_deref())).collect()
                }
                // What it reads of it may depend on its ENVs: all of it then
                Instr::Copy { flags, .. } => flags
                    .iter()
                    .filter_map(|f| f.strip_prefix("--from="))
                    .map(|f| (f, None))
                    .collect(),
                _ => vec![],
            };
            for (from, source) in froms {
                if let Some(result) = self.results.get(from) {
                    writeln!(what, "{from} {result}")?;
                    continue;
                }
                if let Some(BuildContext { uri, .. }) = self.context(from) {
                    let source = source.filter(|s| !s.contains('$'));
                    let hash = context_hash(&Utf8PathBuf::from(uri.as_str()), source)?;
                    writeln!(what, "{from} {source:?} {hash}")?;
                    continue;
                }
                writeln!(what, "{from} {}", self.built[from].key)?;
            }
        }
        Ok(sha256_hex(what))
    }

    async fn build(&self, name: &str) -> Result<Built> {
        let stage = self.stage(name)?;
        let mut built = if stage.from == "scratch" {
            Built {
                layers: vec![],
                env: [].into(),
                shell: DEFAULT_SHELL.map(Into::into).to_vec(),
                workdir: "/".to_owned(),
                key: "scratch".to_owned(),
            }
        } else if let Some(parent) = self.built.get(&stage.from) {
            parent.clone()
        } else {
            let Image { rootfs, env } =
                registry::pull(&self.root, &stage.from, self.mirrors).await?;
            Built {
                layers: vec![rootfs],
                env: env.into_iter().collect(),
                shell: DEFAULT_SHELL.map(Into::into).to_vec(),
                workdir: "/".to_owned(),
                key: format!("image {}", stage.from),
            }
        };
        let key = self.key(name, &built.key)?;
        built.key = key.clone();

        let writes = stage
            .instrs
            .iter()
            .any(|i| matches!(i, Instr::Run { .. } | Instr::Add { .. } | Instr::Copy { .. }));
        if !writes {
            self.settings(name, &mut built)?;
            return Ok(built);
        }

        let dir = self.root.join("stages").join(&key);
        let _lock = locked(&dir.with_extension("lock")).await?;
        if dir.join("upper").exists() {
            info!("reusing kept {name} ({key})");
            self.settings(name, &mut built)?;
            built.layers.push(dir.join("upper"));
            return Ok(built);
        }
        let tmp = dir.with_extension(format!("tmp-{}", std::process::id()));
        rm_rf(&tmp).await?;
        let mut made = built.clone();
        if let Err(e) = self.make(name, &mut made, &tmp).await {
            rm_rf(&tmp).await?;
            return Err(e);
        }
        std::fs::rename(&tmp, &dir).map_err(|e| anyhow!("Failed renaming {tmp}: {e}"))?;
        self.settings(name, &mut built)?;
        built.layers.push(dir.join("upper"));
        Ok(built)
    }

    /// Applies a stage's ENV, SHELL and WORKDIR, without running anything
    fn settings(&self, name: &str, built: &mut Built) -> Result<()> {
        for instr in &self.stage(name)?.instrs {
            match instr {
                Instr::Env(kvs) => {
                    for (k, v) in kvs {
                        let v = expand(v, &built.env)?;
                        let _ = built.env.insert(k.clone(), v);
                    }
                }
                Instr::Shell(shell) => built.shell = shell.clone(),
                Instr::Workdir(dir) => built.workdir = workdir(&built.workdir, dir, &built.env)?,
                _ => {}
            }
        }
        Ok(())
    }

    /// Runs the stage's instructions, writing in `dir`/upper
    async fn make(&self, name: &str, built: &mut Built, dir: &Utf8Path) -> Result<()> {
        let upper = dir.join("upper");
        let work = dir.join("work");
        for d in [&upper, &work] {
            std::fs::create_dir_all(d).map_err(|e| anyhow!("Failed `mkdir -p {d}`: {e}"))?;
        }
        let lowers = built.layers.clone();
        // Stage-scoped, and not inherited
        let mut args: BTreeMap<String, String> = [].into();
        let mut workdirs = vec![];
        for instr in &self.stage(name)?.instrs {
            match instr {
                Instr::Env(kvs) => {
                    for (k, v) in kvs {
                        let v = expand(v, &built.env)?;
                        let _ = built.env.insert(k.clone(), v);
                    }
                }
                Instr::Shell(shell) => built.shell = shell.clone(),
                Instr::Arg(name, default) => {
                    let global = || self.args.get(name).cloned();
                    if let Some(val) =
                        default.clone().or_else(global).or_else(|| platform_arg(name))
                    {
                        let _ = args.insert(name.clone(), val);
                    }
                }
                Instr::Workdir(d) => {
                    built.workdir = workdir(&built.workdir, d, &built.env)?;
                    workdirs.push(built.workdir.clone());
                }
                Instr::Run { network, mounts, script } => {
                    if lowers.is_empty() {
                        bail!("Unsupported RUN in {name:?}: FROM scratch")
                    }
                    let env = scoped(&args, &built.env);
                    let run = Run {
                        lowers: &lowers,
                        upper: &upper,
                        work: &work,
                        network: *network,
                        workdirs: &workdirs,
                        cwd: &built.workdir,
                        env: &env,
                        shell: &built.shell,
                        script,
                    };
                    self.run(name, run, mounts).await?;
                    workdirs.clear();
                }
                Instr::Add { flags, src, dst } => {
                    if !lowers.is_empty() {
                        bail!("Unsupported ADD in {name:?}: not FROM scratch")
                    }
                    let src = expand(src, &args)?;
                    let mut dst = upper.join(dst.trim_start_matches('/'));
                    if instr_dst_is_dir(instr) {
                        dst.push(url_basename(&src)?);
                    }
                    add(&self.root, flags, &src, &dst).await?;
                }
                Instr::Copy { flags, srcs, dst } => {
                    let env = scoped(&args, &built.env);
                    let srcs =
                        srcs.iter().map(|src| expand(src, &env)).collect::<Result<Vec<_>>>()?;
                    let dst = expand(dst, &env)?;
                    if flags.iter().any(|f| f == "--parents") && (!lowers.is_empty() || dst != "/")
                    {
                        bail!("Unsupported COPY --parents in {name:?}: not to / FROM scratch")
                    }
                    self.copy(name, flags, &srcs, &dst, &upper).await?;
                }
                Instr::Other => {}
            }
        }
        rm_rf(&work).await
    }

    /// Host path of what a mount reads
    fn source_of(&self, from: &str, source: Option<&str>) -> Result<Utf8PathBuf> {
        let source = source.unwrap_or("/").trim_start_matches('/');
        if let Some(BuildContext { uri, .. }) = self.context(from) {
            return Ok(Utf8PathBuf::from(uri.as_str()).join(source));
        }
        let Some(Built { layers, .. }) = self.built.get(from) else {
            bail!("BUG: {from:?} wasn't built")
        };
        // The topmost layer that has it
        layers
            .iter()
            .rev()
            .map(|layer| layer.join(source))
            .find(|path| std::fs::symlink_metadata(path).is_ok())
            .ok_or_else(|| anyhow!("No /{source} in {from}"))
    }

    /// Where mounts go, what host path each reads, and whether it is writable: parents first
    fn binds(
        &self,
        mounts: &[Mount],
        env: &BTreeMap<String, String>,
    ) -> Result<Vec<(String, Utf8PathBuf, bool)>> {
        let mut binds = vec![];
        for Mount { from, source, dst, rw } in mounts {
            let source = source.as_deref().map(|source| expand(source, env)).transpose()?;
            let src = self.source_of(from, source.as_deref())?;
            binds.push((expand(dst, env)?, src, *rw));
        }
        binds.sort();
        Ok(binds)
    }

    async fn run(&self, name: &str, run: Run<'_>, mounts: &[Mount]) -> Result<()> {
        let Run { lowers, upper, work, network, workdirs, cwd, env, shell, script } = run;
        let binds = self.binds(mounts, env)?;

        let mut cmd = Command::new("/bin/sh");
        // As BuildKit's RUNs create files
        cmd.arg("-c").arg(r#"umask 022 && exec "$@""#).arg("sh").arg(&self.bwrap);
        cmd.args(["--die-with-parent", "--unshare-all", "--uid", "0", "--gid", "0"]);
        cmd.args(["--hostname", "buildkitsandbox"]);
        if network {
            cmd.arg("--share-net");
        }
        for lower in lowers {
            cmd.arg("--overlay-src").arg(lower);
        }
        cmd.arg("--overlay").arg(upper).arg(work).arg("/");
        cmd.args(["--dev", "/dev", "--proc", "/proc"]);
        let mut stubs = vec![];
        if network {
            cmd.args(["--ro-bind", "/etc/resolv.conf", "/etc/resolv.conf"]);
            stubs.push("/etc/resolv.conf".to_owned());
        }
        // apt can't drop privileges in a namespace of one uid, even to install offline (pinned
        // .debs). A mount: not kept.
        const APT_CONF: &str = "/etc/apt/apt.conf.d/00cargo-green-bwrap";
        if lowers.iter().any(|l| l.join("etc/apt/apt.conf.d").is_dir()) {
            let apt = self.root.join("apt.conf");
            if !apt.exists() {
                std::fs::write(&apt, "APT::Sandbox::User \"root\";\n")
                    .map_err(|e| anyhow!("Failed writing {apt}: {e}"))?;
            }
            cmd.arg("--ro-bind").arg(&apt).arg(APT_CONF);
            stubs.push(APT_CONF.to_owned());
        }
        for dir in workdirs {
            cmd.arg("--dir").arg(dir);
        }
        for (dst, src, rw) in &binds {
            if *rw && src.is_dir() {
                // Writes go to a tmpfs, dropped with the RUN, as BuildKit does
                cmd.arg("--overlay-src").arg(src).arg("--tmp-overlay").arg(dst);
            } else {
                cmd.arg("--ro-bind").arg(src).arg(dst);
            }
            stubs.push(dst.clone());
        }
        cmd.arg("--clearenv");
        for (k, v) in env {
            cmd.arg("--setenv").arg(k).arg(v);
        }
        if !env.contains_key("HOME") {
            cmd.args(["--setenv", "HOME", "/root"]);
        }
        cmd.arg("--chdir").arg(cwd);
        cmd.args(shell).arg(script);
        cmd.stdin(Stdio::null()).kill_on_drop(true);

        info!("RUN of {name}: {cmd:?}");
        let out = cmd.output().await.map_err(|e| anyhow!("Failed starting bwrap: {e}"))?;
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            info!("✔ {line}");
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        for line in stderr.lines() {
            info!("✖ {line}");
        }

        // Drop mount points: what they hid isn't the RUN's
        for stub in stubs {
            let path = upper.join(stub.trim_start_matches('/'));
            match std::fs::symlink_metadata(&path) {
                Ok(md) if md.is_file() && md.len() == 0 => std::fs::remove_file(&path)?,
                Ok(md) if md.is_dir() => {
                    let _ = std::fs::remove_dir(&path);
                }
                _ => {}
            }
        }

        if !out.status.success() {
            let tail: Vec<_> = stderr.lines().rev().take(100).collect();
            let tail: Vec<_> = tail.into_iter().rev().collect();
            bail!("RUN of {name} failed ({}):\n{}", out.status, tail.join("\n"))
        }
        Ok(())
    }

    /// `COPY --link --parents --from=S pivot/./path.. /`, done by the stage's own `cp`
    /// `COPY --from=<stage>`: of what `--parents` keeps (only to `/`, and FROM scratch), or as
    /// BuildKit does with `--chmod` and `--exclude` (of names, from what each source matched):
    /// a directory gets its contents copied, a file goes into `dst` when it ends with a `/`, else
    /// as `dst`. Sources may be globs: matching nothing copies nothing.
    async fn copy(
        &self,
        name: &str,
        flags: &[String],
        srcs: &[String],
        dst: &str,
        into: &Utf8Path,
    ) -> Result<()> {
        let (mut from, mut parents, mut chmod, mut excludes) = (None, false, None, vec![]);
        for flag in flags {
            if flag == "--link" {
            } else if flag == "--parents" {
                parents = true;
            } else if let Some(stage) = flag.strip_prefix("--from=") {
                from = Some(stage);
            } else if let Some(mode) = flag.strip_prefix("--chmod=") {
                chmod = Some(shell_safe(mode, name)?);
            } else if let Some(exclude) = flag.strip_prefix("--exclude=") {
                excludes.push(shell_safe(exclude, name)?);
            } else {
                bail!("Unsupported COPY flag {flag:?} in {name:?}")
            }
        }
        let Some(from) = from else {
            bail!("Unsupported COPY in {name:?}: only COPY --from=<stage>")
        };
        if parents && (chmod.is_some() || !excludes.is_empty()) {
            bail!("Unsupported COPY --parents in {name:?}: with --chmod or --exclude")
        }
        let Some(Built { layers, .. }) = self.built.get(from) else {
            bail!("BUG: {from:?} wasn't built")
        };

        let mut script = String::new();
        for src in srcs {
            if !parents {
                let src = format!("/tmp/from{}", shell_safe(src, name)?);
                let to = format!("/tmp/into{}", shell_safe(dst, name)?);
                let staged = "/tmp/into/.cargo-green-staged";
                let rm = excludes
                    .iter()
                    .map(|ex| format!(" && rm -rf {staged}/{ex}"))
                    .collect::<String>();
                let chmod =
                    chmod.map(|mode| format!(" && chmod -R {mode} {staged}")).unwrap_or_default();
                writeln!(
                    script,
                    r#"for f in {src}; do if [ -e "$f" ] || [ -L "$f" ]; then rm -rf {staged} && mkdir -p {staged} && if [ -d "$f" ] && [ ! -L "$f" ]; then cp -a "$f"/. {staged}/{rm}{chmod} && mkdir -p '{to}' && find {staged} -mindepth 1 -maxdepth 1 -exec cp -a {{}} '{to}'/ \; ; else cp -a "$f" {staged}/{chmod} && mkdir -p "$(dirname '{to}x')" && cp -a {staged}/"$(basename "$f")" '{to}'; fi; fi; done; rm -rf {staged}"#
                )?;
                continue;
            }
            let Some((pivot, path)) = src.split_once("/./") else {
                bail!("Unsupported COPY source {src:?} in {name:?}: no /./ pivot")
            };
            if path.contains(['\'', '"', '$', '`', ' ', ';', '&', '|']) {
                bail!("Unsupported COPY source {src:?} in {name:?}")
            }
            let pivot = if pivot.is_empty() { "/" } else { pivot };
            // Globs that match nothing copy nothing
            writeln!(
                script,
                r#"cd '{pivot}' && for f in {path}; do if [ -e "$f" ] || [ -L "$f" ]; then cp -a --parents "$f" /.cargo-green-copy/; fi; done"#
            )?;
        }

        let mut cmd = Command::new(&self.bwrap);
        cmd.args(["--die-with-parent", "--unshare-all", "--uid", "0", "--gid", "0"]);
        if parents {
            for lower in layers {
                cmd.arg("--overlay-src").arg(lower);
            }
            // Writes (e.g. mount points) go nowhere
            cmd.args(["--tmp-overlay", "/"]);
            cmd.args(["--dev", "/dev", "--proc", "/proc"]);
            cmd.arg("--bind").arg(into).arg("/.cargo-green-copy");
        } else {
            // The host's tools, as the stage copied from may have none (e.g. FROM scratch)
            cmd.args([
                "--ro-bind",
                "/",
                "/",
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "--tmpfs",
                "/tmp",
            ]);
            match layers.as_slice() {
                [] => _ = cmd.args(["--dir", "/tmp/from"]),
                [layer] => _ = cmd.arg("--ro-bind").arg(layer).arg("/tmp/from"),
                layers => {
                    for layer in layers {
                        cmd.arg("--overlay-src").arg(layer);
                    }
                    cmd.args(["--ro-overlay", "/tmp/from"]);
                }
            }
            cmd.arg("--bind").arg(into).arg("/tmp/into");
        }
        cmd.args(["--clearenv", "--setenv", "PATH", "/usr/sbin:/usr/bin:/sbin:/bin"]);
        cmd.args(["/bin/sh", "-euc", &script]);
        cmd.stdin(Stdio::null()).kill_on_drop(true);
        info!("COPY of {name}: {cmd:?}");
        let out = cmd.output().await.map_err(|e| anyhow!("Failed starting bwrap: {e}"))?;
        if !out.status.success() {
            bail!("COPY of {name} failed: {}", String::from_utf8_lossy(&out.stderr))
        }
        Ok(())
    }
}

struct Run<'a> {
    lowers: &'a [Utf8PathBuf],
    upper: &'a Utf8Path,
    work: &'a Utf8Path,
    network: bool,
    workdirs: &'a [String],
    cwd: &'a str,
    env: &'a BTreeMap<String, String>,
    shell: &'a [String],
    script: &'a str,
}

/// What a stage's instructions expand: its ARGs and ENVs, the latter first (as BuildKit does)
#[must_use]
fn scoped(
    args: &BTreeMap<String, String>,
    env: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut scoped = args.clone();
    scoped.extend(env.iter().map(|(k, v)| (k.clone(), v.clone())));
    scoped
}

fn workdir(current: &str, dir: &str, env: &BTreeMap<String, String>) -> Result<String> {
    let dir = expand(dir, env)?;
    Ok(if dir.starts_with('/') { dir } else { format!("{}/{dir}", current.trim_end_matches('/')) })
}

/// `txt`, if it has nothing a shell would read as other than a word (globs aside)
fn shell_safe<'a>(txt: &'a str, name: &str) -> Result<&'a str> {
    if txt.contains(['\'', '"', '$', '`', ' ', ';', '&', '|', '\\', '(', ')', '<', '>']) {
        bail!("Unsupported COPY part {txt:?} in {name:?}")
    }
    Ok(txt)
}

/// BuildKit's automatic platform ARGs, for the host
#[must_use]
fn platform_arg(name: &str) -> Option<String> {
    let (arch, variant) = registry::goarch();
    match name {
        "TARGETPLATFORM" | "BUILDPLATFORM" if variant.is_empty() => Some(format!("linux/{arch}")),
        "TARGETPLATFORM" | "BUILDPLATFORM" => Some(format!("linux/{arch}/{variant}")),
        "TARGETOS" | "BUILDOS" => Some("linux".to_owned()),
        "TARGETARCH" | "BUILDARCH" => Some(arch.to_owned()),
        "TARGETVARIANT" | "BUILDVARIANT" => Some(variant.to_owned()),
        _ => None,
    }
}

/// `ADD`s of our dialect: crates (unpacked), rustup-init, git checkouts
async fn add(root: &Utf8Path, flags: &[String], src: &str, dst: &Utf8Path) -> Result<()> {
    if let Some(sha256) = flags.iter().find_map(|f| f.strip_prefix("--checksum=sha256:")) {
        let blob = fetch(root, src, sha256).await?;
        if flags.iter().any(|f| f == "--unpack") {
            std::fs::create_dir_all(dst).map_err(|e| anyhow!("Failed `mkdir -p {dst}`: {e}"))?;
            return untar(&blob, dst).await;
        }
        if let Some(dir) = dst.parent() {
            std::fs::create_dir_all(dir).map_err(|e| anyhow!("Failed `mkdir -p {dir}`: {e}"))?;
        }
        std::fs::copy(&blob, dst).map_err(|e| anyhow!("Failed copying {blob}: {e}"))?;
        // What ADD gives files it downloads, and what --chmod=u+x adds
        let mode = if flags.iter().any(|f| f == "--chmod=u+x") { 0o700 } else { 0o600 };
        std::fs::set_permissions(dst, std::fs::Permissions::from_mode(mode))?;
        return Ok(());
    }
    if flags.iter().any(|f| f == "--keep-git-dir=false")
        && let Some((url, rev)) = src.rsplit_once('#')
    {
        return checkout(url, rev, dst).await;
    }
    bail!("Unsupported ADD {src:?}")
}

/// Whether an `ADD` downloads a file into a directory, which BuildKit names after its URL. Not
/// git checkouts nor archives: these get put in their destination.
#[must_use]
fn instr_dst_is_dir(instr: &Instr) -> bool {
    matches!(instr, Instr::Add { flags, dst, .. }
        if dst.ends_with('/')
            && flags.iter().any(|f| f.starts_with("--checksum="))
            && !flags.iter().any(|f| f == "--unpack"))
}

/// What BuildKit names a file it downloads into a directory: the last segment of the URL's path,
/// percent-decoded (as Go's `url.URL.Path` is)
pub(crate) fn url_basename(url: &str) -> Result<String> {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let Some(name) = path.rsplit('/').next().filter(|name| !name.is_empty()) else {
        bail!("No file name in URL {url:?}")
    };
    let mut bytes = vec![];
    let mut rest = name.as_bytes();
    while let Some((&b, tail)) = rest.split_first() {
        let hex = |at: usize| tail.get(at).and_then(|c| char::from(*c).to_digit(16));
        match (b, hex(0), hex(1)) {
            (b'%', Some(hi), Some(lo)) => {
                bytes.push(u8::try_from(hi * 16 + lo)?);
                rest = &tail[2..];
            }
            _ => {
                bytes.push(b);
                rest = tail;
            }
        }
    }
    String::from_utf8(bytes).map_err(|e| anyhow!("Bad file name in URL {url:?}: {e}"))
}

/// Downloads `url` once, checking its digest
async fn fetch(root: &Utf8Path, url: &str, sha256: &str) -> Result<Utf8PathBuf> {
    let blobs = root.join("blobs");
    let blob = blobs.join(format!("sha256-{sha256}"));
    if blob.exists() {
        return Ok(blob);
    }
    std::fs::create_dir_all(&blobs).map_err(|e| anyhow!("Failed `mkdir -p {blobs}`: {e}"))?;
    info!("GETing {url}");
    let rep = reqwest::get(url).await.map_err(|e| anyhow!("Failed GETing {url}: {e}"))?;
    if !rep.status().is_success() {
        bail!("Failed GETing {url}: {}", rep.status())
    }
    let bytes = rep.bytes().await.map_err(|e| anyhow!("Failed GETing {url}: {e}"))?;
    let got = sha256_hex(&bytes);
    if got != sha256 {
        bail!("{url} came as sha256:{got}, not sha256:{sha256}")
    }
    let tmp = blob.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, &bytes).map_err(|e| anyhow!("Failed writing {tmp}: {e}"))?;
    std::fs::rename(&tmp, &blob).map_err(|e| anyhow!("Failed renaming {tmp}: {e}"))?;
    Ok(blob)
}

async fn untar(blob: &Utf8Path, dst: &Utf8Path) -> Result<()> {
    let out = Command::new("tar")
        .arg("-xf")
        .arg(blob)
        .arg("-C")
        .arg(dst)
        .args(["--no-same-owner", "--preserve-permissions"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| anyhow!("Failed extracting {blob}: {e}"))?;
    if !out.status.success() {
        bail!("Failed extracting {blob}: {}", String::from_utf8_lossy(&out.stderr))
    }
    Ok(())
}

/// `ADD --keep-git-dir=false url#commit /`: that commit's files, submodules included
async fn checkout(url: &str, rev: &str, dst: &Utf8Path) -> Result<()> {
    std::fs::create_dir_all(dst).map_err(|e| anyhow!("Failed `mkdir -p {dst}`: {e}"))?;
    let git = |args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(dst).args(args);
        cmd.stdin(Stdio::null()).kill_on_drop(true);
        cmd
    };
    for args in [
        &["init", "-q"][..],
        &["fetch", "-q", "--depth=1", url, rev],
        &["-c", "advice.detachedHead=false", "checkout", "-q", "FETCH_HEAD"],
        &["submodule", "update", "-q", "--init", "--recursive", "--depth=1"],
    ] {
        let out = git(args).output().await.map_err(|e| anyhow!("Failed starting git: {e}"))?;
        if !out.status.success() {
            bail!("Failed `git {}`: {}", args.join(" "), String::from_utf8_lossy(&out.stderr))
        }
    }
    let out = Command::new("find")
        .arg(dst)
        .args(["-name", ".git", "-prune", "-exec", "rm", "-rf", "{}", "+"])
        .output()
        .await?;
    if !out.status.success() {
        warn!("Failed removing .git dirs from {dst}: {}", String::from_utf8_lossy(&out.stderr))
    }
    Ok(())
}

/// A result's files, unpacked (all but our md.toml)
/// Contexts that are results (out stages built already, see `Md::do_build`) unpacked once each, where
/// they're kept: named after their recipe, they never change. Also gives what keys them.
async fn unpacked_results(
    root: &Utf8Path,
    contexts: &BTreeSet<BuildContext>,
) -> Result<(BTreeSet<BuildContext>, HashMap<String, String>)> {
    let (mut unpacked, mut results) = (BTreeSet::new(), HashMap::new());
    for BuildContext { name, uri } in contexts {
        let Some(file) = uri.file_name().and_then(|f| f.strip_suffix(".tar.zst")) else {
            let _ = unpacked.insert(BuildContext { name: name.clone(), uri: uri.clone() });
            continue;
        };
        let dir = root.join("results").join(file);
        let _lock = locked(&dir.with_extension("lock")).await?;
        if std::fs::symlink_metadata(&dir).is_err() {
            let tmp = dir.with_extension(format!("tmp-{}", std::process::id()));
            rm_rf(&tmp).await?;
            if let Err(e) = unpack_result(uri, &tmp).await {
                rm_rf(&tmp).await?;
                return Err(e);
            }
            std::fs::rename(&tmp, &dir).map_err(|e| anyhow!("Failed renaming {tmp}: {e}"))?;
        }
        info!("reusing result {uri} for {name}");
        let _ = results.insert(name.to_string(), file.to_owned());
        let _ = unpacked.insert(BuildContext { name: name.clone(), uri: dir });
    }
    Ok((unpacked, results))
}

async fn unpack_result(src: &Utf8Path, dst: &Utf8Path) -> Result<()> {
    std::fs::create_dir_all(dst).map_err(|e| anyhow!("Failed `mkdir -p {dst}`: {e}"))?;
    let (_, tar) = result::stream(src)?;
    let ar = async_tar::Archive::new(tar);
    let mut entries = ar.entries()?;
    while let Some(entry) = futures::StreamExt::next(&mut entries).await {
        let mut entry = entry?;
        let path = entry.path()?.to_string_lossy().into_owned();
        if path == "md.toml" {
            continue;
        }
        let _ = entry.unpack_in(dst.as_std_path()).await?;
    }
    Ok(())
}

/// Hashes what a stage reads of a build context: what's under `source` (all of it if None), names,
/// kinds, exec bits and contents. The same files, the same key: so stages reading a local crate get
/// kept too. Not what its `.dockerignore` names (as [`crate::relative`] writes it: `/path`s), nor
/// what that leaves out anyway (`.git`, dirs tagged `CACHEDIR.TAG` such as target dirs): builds
/// write there.
fn context_hash(root: &Utf8Path, source: Option<&str>) -> Result<String> {
    fn walk(
        root: &Utf8Path,
        rel: &str,
        ignored: &BTreeSet<String>,
        acc: &mut String,
    ) -> Result<()> {
        let path = root.join(rel);
        let md =
            std::fs::symlink_metadata(&path).map_err(|e| anyhow!("Failed to stat {path}: {e}"))?;
        if md.is_symlink() {
            let target = std::fs::read_link(&path)?;
            writeln!(acc, "l {rel:?} {:?}", target.to_string_lossy())?;
        } else if md.is_file() {
            let executable = md.permissions().mode() & 0o111 != 0;
            let contents =
                std::fs::read(&path).map_err(|e| anyhow!("Failed reading {path}: {e}"))?;
            writeln!(acc, "f {rel:?} {executable} {}", sha256_hex(contents))?;
        } else if md.is_dir() {
            if path.join("CACHEDIR.TAG").exists() {
                return Ok(());
            }
            writeln!(acc, "d {rel:?}")?;
            let mut names = vec![];
            for entry in path.read_dir_utf8().map_err(|e| anyhow!("Failed listing {path}: {e}"))? {
                names.push(entry?.file_name().to_owned());
            }
            names.sort();
            for name in names {
                let rel = if rel.is_empty() { name } else { format!("{rel}/{name}") };
                if !ignored.contains(&rel) {
                    walk(root, &rel, ignored, acc)?;
                }
            }
        } else {
            bail!("Unsupported file type: {path}")
        }
        Ok(())
    }
    let mut ignored: BTreeSet<String> = [".dockerignore", ".git"].map(Into::into).into();
    if let Ok(txt) = std::fs::read_to_string(root.join(".dockerignore")) {
        // Patterns other than plain paths only make for keys that change more often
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

/// A directory's files, as the tar exporter gives them
fn tarball(dir: &Utf8Path) -> Result<Vec<u8>> {
    enum Kind {
        Dir,
        File(bool, Vec<u8>),
        Link(String),
    }
    fn walk(dir: &Utf8Path, prefix: &str, acc: &mut Vec<(String, Kind)>) -> Result<()> {
        let mut names = vec![];
        for entry in dir.read_dir_utf8().map_err(|e| anyhow!("Failed `ls {dir}`: {e}"))? {
            names.push(entry?.file_name().to_owned());
        }
        names.sort();
        for name in names {
            let path = dir.join(&name);
            let rel = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
            let md = std::fs::symlink_metadata(&path)?;
            if md.is_dir() {
                acc.push((rel.clone(), Kind::Dir));
                walk(&path, &rel, acc)?;
            } else if md.is_symlink() {
                acc.push((rel, Kind::Link(std::fs::read_link(&path)?.to_string_lossy().into())));
            } else if md.is_file() {
                let executable = md.permissions().mode() & 0o111 != 0;
                acc.push((rel, Kind::File(executable, std::fs::read(&path)?)));
            } else {
                bail!("Unsupported file type: {path}")
            }
        }
        Ok(())
    }
    let mut files = vec![];
    walk(dir, "", &mut files)?;
    let entries: Vec<_> = files
        .iter()
        .map(|(path, kind)| match kind {
            Kind::Dir => Entry::Directory { path: path.clone() },
            Kind::File(executable, contents) => {
                Entry::Regular { path: path.clone(), executable: *executable, contents }
            }
            Kind::Link(target) => Entry::Symlink { path: path.clone(), target: target.clone() },
        })
        .collect();
    ustar::from_entries(&entries)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashMap},
        os::unix::fs::PermissionsExt,
    };

    use camino::Utf8PathBuf;

    use super::{
        Builder, Built, context_hash, instr_dst_is_dir, scoped, tarball, url_basename, workdir,
    };
    use crate::{
        dialect::{Instr, expand, parse},
        md::BuildContext,
        stage::Stage,
    };

    const CONTAINERFILE: &str = r#"ARG SOURCE_DATE_EPOCH=8
FROM scratch AS cratesio-a-1.0.0
ADD --chown=0:0 --unpack --checksum=sha256:aa https://static.crates.io/crates/a/a-1.0.0.crate /
FROM docker.io/library/debian:trixie-slim@sha256:cedb AS rust-0123456789abcdef
SHELL ["/bin/sh", "-eux", "-c"]
ENV CARGO_HOME=/usr/local/cargo
FROM rust-0123456789abcdef AS dep-n-a-1.0.0-1111111111111111
WORKDIR /target/release/deps
RUN --network=none \
  --mount=from=cratesio-a-1.0.0,src=/a-1.0.0,dst=$CARGO_HOME/registry/src/a-1.0.0 \
  <<'EOR'
rustc a
EOR
FROM scratch AS out-1111111111111111
COPY --link --parents --from=dep-n-a-1.0.0-1111111111111111 /target/release/./deps /target/release/./[_12] /
FROM rust-0123456789abcdef AS dep-n-b-0.1.0-2222222222222222
WORKDIR /target/release/deps
RUN --network=none \
  --mount=from=out-1111111111111111,dst=/target/release/deps/liba.rlib,src=/deps/liba.rlib \
  --mount=from=cwd-2222222222222222,dst=/b \
  <<'EOR'
rustc b
EOR
FROM scratch AS out-2222222222222222
COPY --link --parents --from=dep-n-b-0.1.0-2222222222222222 /target/release/./deps /target/release/./[_12] /
"#;

    fn builder<'a>(
        contexts: &'a std::collections::BTreeSet<BuildContext>,
        target: &str,
    ) -> Builder<'a> {
        Builder {
            bwrap: "/usr/bin/bwrap".into(),
            stages: parse(CONTAINERFILE).unwrap(),
            args: BTreeMap::new(),
            contexts,
            mirrors: &[],
            root: "/cache".into(),
            built: HashMap::new(),
            target: target.to_owned(),
            results: HashMap::new(),
        }
    }

    fn contexts() -> std::collections::BTreeSet<BuildContext> {
        [BuildContext { name: Stage::new("cwd-2222222222222222"), uri: "/home/b".into() }].into()
    }

    #[test]
    fn stages_come_after_what_they_read() {
        let contexts = contexts();
        assert_eq!(
            builder(&contexts, "out-2222222222222222").order().unwrap(),
            [
                "rust-0123456789abcdef",
                "cratesio-a-1.0.0",
                "dep-n-a-1.0.0-1111111111111111",
                "out-1111111111111111",
                "dep-n-b-0.1.0-2222222222222222",
                "out-2222222222222222",
            ]
        );
    }

    /// A fresh dir of a local crate, with what it must not be keyed by
    fn local_crate(name: &str) -> Utf8PathBuf {
        let dir =
            std::env::temp_dir().join(format!("cargo-green-test-{name}-{}", std::process::id()));
        let dir = Utf8PathBuf::try_from(dir).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "pub fn f() {}").unwrap();
        std::fs::create_dir_all(dir.join("target/release")).unwrap();
        std::fs::write(
            dir.join("target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("lost")).unwrap();
        std::fs::write(dir.join(".dockerignore"), "/.dockerignore\n/lost\n").unwrap();
        dir
    }

    #[test]
    fn what_reads_a_context_is_keyed_by_its_contents() {
        let dir = local_crate("ctx");
        let contexts =
            [BuildContext { name: Stage::new("cwd-2222222222222222"), uri: dir.as_str().into() }]
                .into();
        let mut b = builder(&contexts, "out-2222222222222222");
        let built = |key: &str| Built {
            layers: vec![],
            env: [].into(),
            shell: vec![],
            workdir: "/".into(),
            key: key.into(),
        };
        let _ = b.built.insert("cratesio-a-1.0.0".into(), built("k"));
        let _ = b.built.insert("out-1111111111111111".into(), built("k"));
        let a = b.key("dep-n-a-1.0.0-1111111111111111", "image").unwrap();
        assert_ne!(a, b.key("dep-n-a-1.0.0-1111111111111111", "other image").unwrap());

        let key = || b.key("dep-n-b-0.1.0-2222222222222222", "image").unwrap();
        let kept = key();
        assert_eq!(kept, key());
        // What builds write, and what isn't part of the context, change nothing
        std::fs::write(dir.join("target/release/x"), "built").unwrap();
        std::fs::write(dir.join(".git/HEAD"), "ref").unwrap();
        std::fs::write(dir.join("lost/x"), "ignored").unwrap();
        std::fs::write(dir.join(".dockerignore"), "/.dockerignore\n/lost\n# more\n").unwrap();
        assert_eq!(kept, key(), "unread");

        std::fs::write(dir.join("src/lib.rs"), "pub fn g() {}").unwrap();
        assert_ne!(kept, key(), "edited");
        std::fs::write(dir.join("src/lib.rs"), "pub fn f() {}").unwrap();
        assert_eq!(kept, key(), "reverted");
        std::fs::set_permissions(dir.join("src/lib.rs"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        assert_ne!(kept, key(), "chmod +x");
        std::fs::set_permissions(dir.join("src/lib.rs"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        std::fs::write(dir.join("src/new.rs"), "").unwrap();
        assert_ne!(kept, key(), "added");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_mounts_read_of_a_context_keys_them() {
        let dir = local_crate("ctx-src");
        std::fs::write(dir.join("README.md"), "hi").unwrap();
        let src = || context_hash(&dir, Some("/src")).unwrap();
        let (all, of_src) = (context_hash(&dir, None).unwrap(), src());
        assert_ne!(all, of_src);
        std::fs::write(dir.join("README.md"), "hello").unwrap();
        assert_ne!(all, context_hash(&dir, None).unwrap());
        assert_eq!(of_src, src(), "not under /src");
        std::fs::write(dir.join("src/lib.rs"), "").unwrap();
        assert_ne!(of_src, src());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_reads_results_is_kept_after_them() {
        let result = |name: &str| BuildContext { name: Stage::new(name), uri: "/kept".into() };
        let contexts = [result("out-1111111111111111"), result("cwd-2222222222222222")].into();
        let mut b = builder(&contexts, "out-2222222222222222");
        assert!(!b.order().unwrap().contains(&"out-1111111111111111".to_owned()), "not rebuilt");

        let mut key = |of_a: &str| {
            b.results = [
                ("out-1111111111111111".to_owned(), format!("out-1111111111111111-{of_a}")),
                ("cwd-2222222222222222".to_owned(), "cwd".to_owned()),
            ]
            .into();
            b.key("dep-n-b-0.1.0-2222222222222222", "image").unwrap()
        };
        let kept = key("aaaaaaaaaaaaaaaa");
        assert_eq!(kept, key("aaaaaaaaaaaaaaaa"));
        assert_ne!(kept, key("bbbbbbbbbbbbbbbb"), "another recipe of a");
    }

    #[test]
    fn writable_sources_go_where_the_base_env_says() {
        const WRITABLE: &str = r#"FROM docker.io/library/debian:trixie-slim@sha256:cedb AS rust-0123456789abcdef
ENV CARGO_HOME=/usr/local/cargo
FROM scratch AS cratesio-a-1.0.0
ADD --chown=0:0 --unpack --checksum=sha256:aa https://static.crates.io/crates/a/a-1.0.0.crate /
FROM rust-0123456789abcdef AS run-z-a-1.0.0-1111111111111111
COPY --link --from=cratesio-a-1.0.0 /a-1.0.0 $CARGO_HOME/registry/src/a-1.0.0
RUN --network=none <<'EOR'
./build-script-build
EOR
FROM rust-0123456789abcdef AS dep-n-a-1.0.0-2222222222222222
ARG ROOT=/registry
RUN --network=none \
  --mount=from=run-z-a-1.0.0-1111111111111111,src=$CARGO_HOME${ROOT}/src/a-1.0.0,dst=$CARGO_HOME/registry/src/a-1.0.0,rw \
  <<'EOR'
rustc a
EOR
"#;
        let layer = Utf8PathBuf::try_from(
            std::env::temp_dir().join(format!("cargo-green-test-bwrap-w-{}", std::process::id())),
        )
        .unwrap();
        let written = layer.join("usr/local/cargo/registry/src/a-1.0.0");
        std::fs::create_dir_all(&written).unwrap();

        let contexts = [].into();
        let mut b = builder(&contexts, "dep-n-a-1.0.0-2222222222222222");
        b.stages = parse(WRITABLE).unwrap();
        let mut base = Built {
            layers: vec![],
            env: [].into(),
            shell: vec![],
            workdir: "/".into(),
            key: "k".into(),
        };
        b.settings("rust-0123456789abcdef", &mut base).unwrap();

        let Instr::Copy { srcs, dst, .. } = &b.stages["run-z-a-1.0.0-1111111111111111"].instrs[0]
        else {
            panic!("not a COPY")
        };
        let env = scoped(&[].into(), &base.env);
        assert_eq!(expand(&srcs[0], &env).unwrap(), "/a-1.0.0");
        assert_eq!(expand(dst, &env).unwrap(), "/usr/local/cargo/registry/src/a-1.0.0");

        let mut run_z = base.clone();
        run_z.layers.push(layer.clone());
        let _ = b.built.insert("run-z-a-1.0.0-1111111111111111".into(), run_z);
        let Instr::Run { mounts, .. } = &b.stages["dep-n-a-1.0.0-2222222222222222"].instrs[1]
        else {
            panic!("not a RUN")
        };
        let args = [("ROOT".to_owned(), "/registry".to_owned())].into();
        let binds = b.binds(mounts, &scoped(&args, &base.env));
        std::fs::remove_dir_all(&layer).unwrap();
        assert_eq!(
            binds.unwrap(),
            [("/usr/local/cargo/registry/src/a-1.0.0".to_owned(), written, true)]
        );
    }

    #[test]
    fn downloads_into_dirs_are_named_after_their_url() {
        assert_eq!(
            url_basename("https://snapshot.debian.org/archive/debian/20260421T000000Z/pool/main/o/openssl/openssl_3.5.5-1%7edeb13u2_amd64.deb").unwrap(),
            "openssl_3.5.5-1~deb13u2_amd64.deb"
        );
        assert_eq!(url_basename("https://x/a%2bb%zz?q=1#f").unwrap(), "a+b%zz");
        assert!(url_basename("https://x/dir/").is_err());

        let add = |flags: &[&str], src: &str, dst: &str| Instr::Add {
            flags: flags.iter().map(|&f| f.to_owned()).collect(),
            src: src.to_owned(),
            dst: dst.to_owned(),
        };
        let deb = "https://snapshot.debian.org/pool/main/o/openssl/openssl_3.5.5_amd64.deb";
        assert!(instr_dst_is_dir(&add(&["--checksum=sha256:8f86"], deb, "/debs/")));
        assert!(!instr_dst_is_dir(&add(&["--checksum=sha256:8f86"], deb, "/debs/o.deb")));
        let dist = "https://static.rust-lang.org/dist/cargo.tar.xz";
        assert!(!instr_dst_is_dir(&add(
            &["--link", "--unpack", "--checksum=sha256:8e17"],
            dist,
            "/"
        )));
        // A git checkout goes in its destination, as is
        let git =
            "https://github.com/fenollp/buildxargs.git#0060a682a2f84b295cfd2cff36602784f36ed9cf";
        assert!(!instr_dst_is_dir(&add(&["--keep-git-dir=false"], git, "/")));
    }

    #[test]
    fn workdirs() {
        let env = [("H".to_owned(), "/h".to_owned())].into();
        assert_eq!(workdir("/", "$H/x", &env).unwrap(), "/h/x");
        assert_eq!(workdir("/a/", "b", &env).unwrap(), "/a/b");
    }

    #[test]
    fn tarballs_list_dirs_before_their_files_sorted() {
        let dir =
            std::env::temp_dir().join(format!("cargo-green-test-bwrap-{}", std::process::id()));
        let dir = Utf8PathBuf::try_from(dir).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("deps")).unwrap();
        std::fs::write(dir.join("2"), "w\n").unwrap();
        std::fs::write(dir.join("deps/x"), "x").unwrap();
        std::fs::set_permissions(dir.join("deps/x"), std::fs::Permissions::from_mode(0o775))
            .unwrap();
        std::os::unix::fs::symlink("x", dir.join("deps/l")).unwrap();
        let tar = tarball(&dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        let names: Vec<_> = tar
            .chunks(512)
            .filter(|h| h[257..262] == *b"ustar")
            .map(|h| {
                (
                    String::from_utf8_lossy(&h[..20]).trim_end_matches('\0').to_owned(),
                    h[156],
                    h[100..107].to_vec(),
                )
            })
            .collect();
        assert_eq!(
            names,
            [
                ("2".into(), b'0', b"0000644".to_vec()),
                ("deps/".into(), b'5', b"0000755".to_vec()),
                ("deps/l".into(), b'2', b"0000777".to_vec()),
                ("deps/x".into(), b'0', b"0000755".to_vec()),
            ]
        );
    }
}

#[cfg(test)]
mod scopes_for_all {
    use std::collections::BTreeMap;

    use proptest::prelude::*;

    use super::scoped;

    proptest! {
        #[test]
        fn envs_win_over_args(
            args in prop::collection::btree_map("[A-Z_]{1,3}", "[a-z/]{0,8}", 0..8),
            env in prop::collection::btree_map("[A-Z_]{1,3}", "[a-z/]{0,8}", 0..8),
        ) {
            let scoped = scoped(&args, &env);
            let keys: BTreeMap<_, _> = args.keys().chain(env.keys()).map(|k| (k, ())).collect();
            prop_assert_eq!(scoped.len(), keys.len());
            for (k, v) in &scoped {
                prop_assert_eq!(Some(v), env.get(k).or_else(|| args.get(k)));
            }
        }
    }
}

#[cfg(test)]
mod url_names_for_all {
    use std::fmt::Write;

    use proptest::prelude::*;

    use super::url_basename;

    proptest! {
        #[test]
        fn percent_encoded_names_decode_back(name in "[^/?#]{1,24}", all in any::<bool>()) {
            // Encoded as a URL may be: some or all of its bytes
            let mut encoded = String::new();
            for b in name.bytes() {
                if all || !b.is_ascii_alphanumeric() {
                    write!(encoded, "%{b:02X}").unwrap();
                } else {
                    encoded.push(char::from(b));
                }
            }
            let url = format!("https://snapshot.debian.org/pool/{encoded}?x=1");
            prop_assert_eq!(url_basename(&url).unwrap(), name);
        }
    }
}

#[cfg(test)]
mod context_keys_for_all {
    use std::collections::BTreeMap;

    use camino::Utf8PathBuf;
    use proptest::prelude::*;

    use super::context_hash;

    proptest! {
        #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]

        #[test]
        fn only_read_files_key_contexts(
            files in prop::collection::btree_map("[a-z]{1,8}", prop::collection::vec(any::<u8>(), 0..64), 1..8),
            pick in any::<prop::sample::Index>(),
            junk in prop::collection::vec(any::<u8>(), 0..64),
        ) {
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
            let key = context_hash(&dir, None).unwrap();

            std::fs::write(dir.join("t/out"), &junk).unwrap();
            std::fs::write(dir.join(".dockerignore"), &junk).unwrap();
            let unread = context_hash(&dir, None).unwrap();

            let (name, contents) = pick.get(&files.iter().collect::<Vec<_>>()).to_owned();
            let mut edited = contents.clone();
            edited.push(0);
            std::fs::write(dir.join("src").join(name), &edited).unwrap();
            let changed = context_hash(&dir, None).unwrap();
            std::fs::remove_dir_all(&dir).unwrap();

            prop_assert_eq!(&key, &unread);
            prop_assert_ne!(&key, &changed);
        }
    }
}
