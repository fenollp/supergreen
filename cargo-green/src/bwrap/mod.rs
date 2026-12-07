//! The `bwrap` runner: builds the stages we write with bubblewrap, right on the host.
//!
//! No daemon: each stage's files are a stack of directories, its image's root filesystem (pulled
//! from its registry, see [`registry`]) at the bottom and a directory per stage above, which RUNs
//! write to through an overlay mount, as uid 0 in a user namespace. Same base image, same
//! commands, same paths as with BuildKit: so the same bits, linked outputs included. RUNs that
//! BuildKit gives network access to (e.g. the base's `apt-get` and `rustup-init`) get it too.
//!
//! Stages that don't depend on build contexts are kept, under `$XDG_CACHE_HOME/cargo-green/bwrap`,
//! named after what they're made of (as BuildKit's cache keys are).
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

use self::registry::Image;
use crate::{
    build::Effects,
    cache::result::{self, ResultWriter},
    dialect::{Instr, Mount, ParsedStage, expand, parse},
    dirs::Dirs,
    ext::sha256_hex,
    green::Green,
    md::{BuildContext, MdId},
    stage::Stage,
    ustar::{self, Entry},
};

mod registry;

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
    /// What it's made of. None: not kept, as it depends on a build context.
    key: Option<String>,
}

/// An exclusive lock, held until dropped
pub(super) async fn locked(path: &Utf8Path) -> Result<File> {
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
pub(super) async fn rm_rf(path: &Utf8Path) -> Result<()> {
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
    /// Builds `target`, then hands what it exports over as the tar exporter would.
    pub(crate) async fn bwrap_build(
        &self,
        containerfile: &Utf8Path,
        target: &Stage,
        contexts: &BTreeSet<BuildContext>,
        out_dir: Option<&Utf8Path>,
    ) -> (String, Result<(ExitStatus, Effects, Option<ResultWriter>)>) {
        let call = format!("bwrap: {target} of {containerfile}");
        let built = async {
            let Some(dirs) = &self.paths.dirs else { bail!("No cache dir: no valid $HOME") };
            let Some(cache) = dirs.results.parent() else { bail!("No cache dir") };
            let bwrap = self.runner.executable()?.to_owned();

            let txt = std::fs::read_to_string(containerfile)
                .map_err(|e| anyhow!("Failed reading {containerfile}: {e}"))?;
            let tmp = cache.join("bwrap").join("tmp").join(format!(
                "{target}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos()
            ));
            let mut b = Builder {
                bwrap,
                stages: parse(&txt)?,
                contexts,
                root: cache.join("bwrap"),
                tmp: tmp.clone(),
                built: HashMap::new(),
                target: target.to_string(),
                dirs: dirs.clone(),
            };
            let exported = b.export().await;
            rm_rf(&tmp).await?;
            let tar = exported.map_err(|e| anyhow!("Unable to build {target} with bwrap: {e}"))?;

            let built = ExitStatus::from_raw(0);
            let Some(out_dir) = out_dir else { return Ok((built, Effects::default(), None)) };
            let (cod, effects, result) = self
                .paths
                .build_stdout(Cursor::new(tar), target.to_owned(), out_dir.to_owned())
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
    contexts: &'a BTreeSet<BuildContext>,
    /// Where stages and images are kept
    root: Utf8PathBuf,
    /// Where stages that aren't kept get built
    tmp: Utf8PathBuf,
    built: HashMap<String, Built>,
    target: String,
    /// Where results are: for out stages of contexts, built already
    dirs: Dirs,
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

    /// What a stage is made of, unless it depends on a build context
    fn key(&self, name: &str, parent: &str) -> Result<Option<String>> {
        let stage = self.stage(name)?;
        let mut what = format!("{KEYS_VERSION}\n{parent}\n{:?}\n", stage.instrs);
        for instr in &stage.instrs {
            let froms: Vec<&str> = match instr {
                Instr::Run { mounts, .. } => mounts.iter().map(|m| m.from.as_str()).collect(),
                Instr::Copy { flags, .. } => {
                    flags.iter().filter_map(|f| f.strip_prefix("--from=")).collect()
                }
                _ => vec![],
            };
            for from in froms {
                if self.context(from).is_some() {
                    return Ok(None);
                }
                let Some(key) = &self.built[from].key else { return Ok(None) };
                writeln!(what, "{from} {key}")?;
            }
        }
        Ok(Some(sha256_hex(what)))
    }

    async fn build(&self, name: &str) -> Result<Built> {
        let stage = self.stage(name)?;
        let mut built = if stage.from == "scratch" {
            Built {
                layers: vec![],
                env: [].into(),
                shell: DEFAULT_SHELL.map(Into::into).to_vec(),
                workdir: "/".to_owned(),
                key: Some("scratch".to_owned()),
            }
        } else if let Some(parent) = self.built.get(&stage.from) {
            parent.clone()
        } else {
            let Image { rootfs, env } = registry::pull(&self.root, &stage.from).await?;
            Built {
                layers: vec![rootfs],
                env: env.into_iter().collect(),
                shell: DEFAULT_SHELL.map(Into::into).to_vec(),
                workdir: "/".to_owned(),
                key: Some(format!("image {}", stage.from)),
            }
        };
        let key = match &built.key {
            Some(parent) => self.key(name, parent)?,
            None => None,
        };
        built.key = key.clone();

        let writes = stage
            .instrs
            .iter()
            .any(|i| matches!(i, Instr::Run { .. } | Instr::Add { .. } | Instr::Copy { .. }));
        if !writes {
            self.settings(name, &mut built)?;
            return Ok(built);
        }

        let Some(key) = key else {
            let dir = self.tmp.join(name);
            if name != self.target
                && let Some(mdid) = name.strip_prefix("out-")
                && mdid.len() == 16
                && mdid.bytes().all(|b| b.is_ascii_hexdigit())
            {
                let stage = Stage::output(MdId::from(mdid));
                // Built already, before this crate (cargo builds deps first)
                let src = self.dirs.result_from_stage(&stage);
                if src.exists() {
                    info!("reusing result {src} for {name}");
                    let upper = dir.join("upper");
                    unpack_result(&src, &upper).await?;
                    built.layers.push(upper);
                    return Ok(built);
                }
            }
            self.make(name, &mut built, &dir).await?;
            built.layers.push(dir.join("upper"));
            return Ok(built);
        };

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
                    if let Some(val) = default.clone().or_else(|| platform_arg(name)) {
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
                    let mut env = args.clone();
                    env.extend(built.env.clone());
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
                    add(&self.root, flags, src, &upper.join(dst.trim_start_matches('/'))).await?;
                }
                Instr::Copy { flags, srcs, dst } => {
                    if !lowers.is_empty() || dst != "/" {
                        bail!("Unsupported COPY in {name:?}: not to / FROM scratch")
                    }
                    self.copy(name, flags, srcs, &upper).await?;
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

    async fn run(&self, name: &str, run: Run<'_>, mounts: &[Mount]) -> Result<()> {
        let Run { lowers, upper, work, network, workdirs, cwd, env, shell, script } = run;
        let mut binds = vec![];
        for Mount { from, source, dst } in mounts {
            let src = self.source_of(from, source.as_deref())?;
            binds.push((expand(dst, env)?, src));
        }
        // Parents before what's in them
        binds.sort();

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
            // apt can't drop privileges in a namespace of one uid. A mount: not kept.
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
        }
        for dir in workdirs {
            cmd.arg("--dir").arg(dir);
        }
        for (dst, src) in &binds {
            cmd.arg("--ro-bind").arg(src).arg(dst);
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
    async fn copy(
        &self,
        name: &str,
        flags: &[String],
        srcs: &[String],
        into: &Utf8Path,
    ) -> Result<()> {
        let mut from = None;
        let mut parents = false;
        for flag in flags {
            match flag.as_str() {
                "--link" => {}
                "--parents" => parents = true,
                _ => match flag.strip_prefix("--from=") {
                    Some(stage) => from = Some(stage),
                    None => bail!("Unsupported COPY flag {flag:?} in {name:?}"),
                },
            }
        }
        let (Some(from), true) = (from, parents) else {
            bail!("Unsupported COPY in {name:?}: only COPY --parents --from=<stage>")
        };
        let Some(Built { layers, .. }) = self.built.get(from) else {
            bail!("BUG: {from:?} wasn't built")
        };

        let mut script = String::new();
        for src in srcs {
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
        for lower in layers {
            cmd.arg("--overlay-src").arg(lower);
        }
        // Writes (e.g. mount points) go nowhere
        cmd.args(["--tmp-overlay", "/"]);
        cmd.args(["--dev", "/dev", "--proc", "/proc"]);
        cmd.arg("--bind").arg(into).arg("/.cargo-green-copy");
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

fn workdir(current: &str, dir: &str, env: &BTreeMap<String, String>) -> Result<String> {
    let dir = expand(dir, env)?;
    Ok(if dir.starts_with('/') { dir } else { format!("{}/{dir}", current.trim_end_matches('/')) })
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
    use std::{collections::HashMap, os::unix::fs::PermissionsExt};

    use camino::Utf8PathBuf;

    use super::{Builder, Built, tarball, workdir};
    use crate::{dialect::parse, dirs::Dirs, md::BuildContext, stage::Stage};

    const CONTAINERFILE: &str = r#"ARG SOURCE_DATE_EPOCH=8
FROM scratch AS cratesio-a-1.0.0
ADD --chown=0:0 --unpack --checksum=sha256:aa https://static.crates.io/crates/a/a-1.0.0.crate /
FROM docker.io/library/debian:trixie-slim@sha256:cedb AS rust-0123456789abcdef
SHELL ["/bin/sh", "-eux", "-c"]
ENV CARGO_HOME=/usr/local/cargo
FROM rust-0123456789abcdef AS dep-n-a-1.0.0-1111111111111111
WORKDIR /target/release/deps
RUN --network=none \
  --mount=from=cratesio-a-1.0.0,source=/a-1.0.0,dst=$CARGO_HOME/registry/src/a-1.0.0 \
  <<'EOR'
rustc a
EOR
FROM scratch AS out-1111111111111111
COPY --link --parents --from=dep-n-a-1.0.0-1111111111111111 /target/release/./deps /target/release/./[_12] /
FROM rust-0123456789abcdef AS dep-n-b-0.1.0-2222222222222222
WORKDIR /target/release/deps
RUN --network=none \
  --mount=from=out-1111111111111111,dst=/target/release/deps/liba.rlib,source=/deps/liba.rlib \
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
            contexts,
            root: "/cache".into(),
            tmp: "/tmp".into(),
            built: HashMap::new(),
            target: target.to_owned(),
            dirs: Dirs::faked(),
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

    #[test]
    fn what_reads_a_context_isnt_kept() {
        let contexts = contexts();
        let mut b = builder(&contexts, "out-2222222222222222");
        let built = |key: Option<&str>| Built {
            layers: vec![],
            env: [].into(),
            shell: vec![],
            workdir: "/".into(),
            key: key.map(Into::into),
        };
        let _ = b.built.insert("cratesio-a-1.0.0".into(), built(Some("k")));
        let _ = b.built.insert("out-1111111111111111".into(), built(Some("k")));
        let a = b.key("dep-n-a-1.0.0-1111111111111111", "image").unwrap();
        assert!(a.is_some());
        assert_ne!(a, b.key("dep-n-a-1.0.0-1111111111111111", "other image").unwrap());
        assert_eq!(b.key("dep-n-b-0.1.0-2222222222222222", "image").unwrap(), None);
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
