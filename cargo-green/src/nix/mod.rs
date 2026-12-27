//! The `nix` runner: builds the stages we write with Nix rather than BuildKit.
//!
//! Each build's Containerfile gets translated into a Nix expression (see [`translate`]): stages
//! become derivations running the same `RUN`s, at the same paths (in a `bwrap` sandbox within
//! Nix's), with the same official Rust toolchains. Their outputs are what BuildKit's tar exporter
//! would export: read back (as a NAR) and turned into the same tarball (see [`crate::ustar`]), they make
//! the same results.
//!
//! Bases whose RUNs need no network (their OS packages and toolchain are pinned, then `ADD`ed by
//! checksum) are built whole, from their image's layers: then everything comes out the same bits
//! as BuildKit's. Otherwise (or with experiment `nixcrates`) only their toolchain is taken: crates
//! that don't link (rlibs, rmetas) still come out the same, but what links (bins, proc-macros,
//! build scripts) uses another C toolchain (Nix's), so these results are named apart.

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    io::Cursor,
    os::unix::process::ExitStatusExt,
    process::{ExitStatus, Stdio},
};

use anyhow::{Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use log::info;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
};

use crate::{
    build::Effects,
    cache::result::ResultWriter,
    dialect::{Instr, ParsedStage, parse},
    dirs::hash,
    green::Green,
    md::BuildContext,
    registry::{Layers, layers},
    runner::Runner,
    stage::Stage,
    sys::fs,
    ustar,
};

mod nar;
mod translate;

const LIB: &str = include_str!("lib.nix");

/// nixos-26.11
const NIXPKGS: &str = r#"builtins.fetchTarball {
    url = "https://github.com/NixOS/nixpkgs/archive/dd3cfcafd3168dacca0c76edcb40f60247041ade.tar.gz";
    sha256 = "10nsp2fbam3imvd36mb2h47ma0ysj963z0ipgvyv0k18pl3r9hjg";
  }"#;

/// Whether this variable is used by `nix-build` & co
#[must_use]
pub(crate) fn is_env(var: &str) -> bool {
    var.starts_with("NIX_") || ["HOME", "USER", "TMPDIR"].contains(&var) || var.starts_with("XDG_")
}

impl Green {
    fn nix_cmd(&self, exe: &str) -> Result<Command> {
        let nix_build = self.runner.executable()?;
        let exe = nix_build.with_file_name(exe);
        let mut cmd = Command::new(exe);
        cmd.kill_on_drop(true);
        cmd.stdin(Stdio::null());
        cmd.env_clear();
        // Only for Nix: other runners' builds don't need these
        for (var, val) in self.env.iter().filter(|(var, _)| Runner::is_env(var) || is_env(var)) {
            cmd.env(var, val);
        }
        Ok(cmd)
    }

    /// Builds `target`, then hands what it exports over as the tar exporter would.
    pub(crate) async fn nix_build(
        &self,
        containerfile: &Utf8Path,
        target: &Stage,
        contexts: &BTreeSet<BuildContext>,
        out: Option<(&Utf8Path, Option<&Utf8Path>)>,
    ) -> (String, Result<(ExitStatus, Effects, Option<ResultWriter>)>) {
        let expr = containerfile.with_extension("nix");
        let call = format!("nix-build --no-out-link {expr}");
        let built = async {
            let txt = fs()
                .read_to_string(containerfile)
                .map_err(|e| anyhow!("Failed reading {containerfile}: {e}"))?;
            let images = self.images_of(&txt).await?;
            self.write_nix_expression(
                &txt,
                containerfile,
                target,
                contexts,
                &expr,
                images.as_ref(),
            )?;
            let path = self.run_nix_build(&call, &[expr.as_str()]).await?;
            if self.nixcrates() {
                self.keep(target, &path).await?;
            }
            let built = ExitStatus::from_raw(0);
            let Some((out_dir, result)) = out else { return Ok((built, Effects::default(), None)) };

            let tar = self.nix_exported(&path).await?;
            let (cod, effects, result) = self
                .computed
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

    /// The layers of the images bases are `FROM`, when results are to be BuildKit's bits (they
    /// aren't named apart): these bases then get built whole, as BuildKit would. Otherwise none:
    /// bases only lend their toolchain.
    async fn images_of(&self, containerfile: &str) -> Result<Option<HashMap<String, Layers>>> {
        let Some(dirs) = &self.computed.paths.dirs else { bail!("No cache dir: no valid $HOME") };
        if dirs.results_suffix.is_some() {
            return Ok(None);
        }
        let Some(cache) = dirs.results.parent() else { bail!("No cache dir") };
        let cache = cache.join("nix");
        let stages = parse(containerfile)?;
        let mut images = HashMap::new();
        for ParsedStage { from, instrs } in stages.values() {
            if from == "scratch" || stages.contains_key(from) || images.contains_key(from) {
                continue;
            }
            if !instrs.iter().any(|i| matches!(i, Instr::Run { .. })) {
                continue; // Not a base, e.g. xx
            }
            let layers = layers(&cache, from, &self.registry_mirrors).await?;
            let _ = images.insert(from.clone(), layers);
        }
        Ok(Some(images))
    }

    /// Keeps a built store path from Nix's garbage collection, for binary caches to serve it
    async fn keep(&self, target: &Stage, path: &Utf8Path) -> Result<()> {
        let Some(dirs) = &self.computed.paths.dirs else { bail!("No cache dir: no valid $HOME") };
        let Some(cache) = dirs.results.parent() else { bail!("No cache dir") };
        let roots = cache.join("nix").join("gcroots");
        fs().create_dir_all(&roots).map_err(|e| anyhow!("Failed `mkdir -p {roots}`: {e}"))?;
        let root = roots.join(target.as_str());
        let mut cmd = self.nix_cmd("nix-store")?;
        cmd.arg("--add-root").arg(&root).arg("--realise").arg(path);
        let out = cmd.output().await.map_err(|e| anyhow!("Failed rooting {path}: {e}"))?;
        if !out.status.success() {
            bail!("Failed rooting {path}: {}", String::from_utf8_lossy(&out.stderr))
        }
        Ok(())
    }

    fn write_nix_expression(
        &self,
        txt: &str,
        containerfile: &Utf8Path,
        target: &Stage,
        contexts: &BTreeSet<BuildContext>,
        expr: &Utf8Path,
        images: Option<&HashMap<String, Layers>>,
    ) -> Result<()> {
        // Written once, next to what uses it
        let lib = containerfile.with_file_name(format!("green-{}.nix", hash(LIB)));
        if !fs().exists(&lib) {
            fs().write_atomic(&lib, LIB).map_err(|e| anyhow!("Failed writing {lib}: {e}"))?;
        }

        let nix = translate::translate(txt, target, contexts, &lib, NIXPKGS, images)
            .map_err(|e| anyhow!("Unable to build {target} with Nix: {e}"))?;
        fs().write_atomic(expr, &nix).map_err(|e| anyhow!("Failed writing {expr}: {e}"))
    }

    /// The store path of what got built
    async fn run_nix_build(&self, call: &str, args: &[&str]) -> Result<Utf8PathBuf> {
        let mut cmd = self.nix_cmd("nix-build")?;
        cmd.arg("--no-out-link").args(args);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        info!("Starting `{call}`");

        let mut child = cmd.spawn().map_err(|e| anyhow!("Failed starting `{call}`: {e}"))?;
        let stderr = child.stderr.take().expect("piped");
        let logs = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            let mut tail = VecDeque::new();
            while let Ok(Some(line)) = lines.next_line().await {
                info!("✖ {line}");
                tail.push_back(line);
                if tail.len() > 100 {
                    let _ = tail.pop_front();
                }
            }
            Vec::from(tail)
        });
        let out = child.wait_with_output().await.map_err(|e| anyhow!("Failed `{call}`: {e}"))?;
        let tail = logs.await.unwrap_or_default();
        if !out.status.success() {
            bail!("Runner failed: `{call}`:\n{}", tail.join("\n"))
        }

        let stdout = String::from_utf8_lossy(&out.stdout);
        let Some(path) = stdout.lines().rfind(|line| line.starts_with('/')) else {
            bail!("`{call}` built no store path: {stdout:?}")
        };
        info!("built {path}");
        Ok(path.into())
    }

    /// Builds the given Nix expression, which may use `nixpkgs`: the store path it built
    pub(crate) async fn nix_build_expr(&self, expr: &str) -> Result<Utf8PathBuf> {
        let expr = format!("let nixpkgs = {NIXPKGS}; in {expr}");
        self.run_nix_build("nix-build --no-out-link --expr ..", &["--expr", &expr]).await
    }

    /// What the tar exporter would export of this store path
    pub(crate) async fn nix_exported(&self, path: &Utf8Path) -> Result<Vec<u8>> {
        ustar::from_entries(&nar::entries(&self.nix_dump(path).await?)?)
    }

    /// What `nix-store --version` says
    pub(crate) async fn nix_store_version(&self) -> Result<String> {
        let mut cmd = self.nix_cmd("nix-store")?;
        let out = cmd.arg("--version").output().await;
        let out = out.map_err(|e| anyhow!("Failed `nix-store --version`: {e}"))?;
        if !out.status.success() {
            bail!("Failed `nix-store --version`: {}", String::from_utf8_lossy(&out.stderr))
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    async fn nix_dump(&self, path: &Utf8Path) -> Result<Vec<u8>> {
        let mut cmd = self.nix_cmd("nix-store")?;
        cmd.arg("--dump").arg(path);
        let out = cmd.output().await.map_err(|e| anyhow!("Failed dumping {path}: {e}"))?;
        if !out.status.success() {
            bail!("Failed dumping {path}: {}", String::from_utf8_lossy(&out.stderr))
        }
        Ok(out.stdout)
    }
}
