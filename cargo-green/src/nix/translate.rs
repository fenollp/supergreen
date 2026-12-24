//! Turns the Containerfiles we write into Nix expressions building the same stages.
//!
//! Only our own dialect: global `ARG`s (expanded in `ADD`s), a Rust base `FROM` an image (only
//! its ENVs and the toolchain it `COPY`s from a stage `ADD`ing it are taken), `ADD`s of crates and
//! git checkouts, RUN stages `FROM` a base (`WORKDIR`s then one `RUN`, with
//! `--mount`s and a heredoc), and `COPY` stages picking what a RUN wrote (with `--parents` or not).
//!
//! A base whose RUNs need no network (what they install is pinned: OS packages and the toolchain
//! get `ADD`ed by checksum) is built whole when given its image's layers: what gets built atop it
//! is then the same bits as with BuildKit. Otherwise only its toolchain is taken from it, and what
//! links gets linked by Nix's own C toolchain.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Result, anyhow, bail};
use camino::Utf8Path;
use log::warn;

use crate::{
    bwrap::url_basename,
    dialect::{Instr, Mount, ParsedStage, expand, global_args, parse},
    md::BuildContext,
    registry::Layers,
};

/// What `$PATH` is in the images we start from
const IMAGE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// A Nix string literal
fn nix_str(s: &str) -> String {
    let escaped = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace("${", "\\${")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    format!("\"{escaped}\"")
}

/// A Nix identifier for a stage
fn ident(stage: &str) -> String {
    format!("s_{}", stage.replace(|c: char| !(c.is_ascii_alphanumeric() || c == '-'), "_"))
}

struct Base {
    /// Either a whole base (`g.base`) or just its toolchain (`g.toolchain`)
    whole: bool,
    id: String,
    env: BTreeMap<String, String>,
}

struct Translator<'a> {
    /// Global `ARG`s' defaults
    args: BTreeMap<String, String>,
    stages: HashMap<String, ParsedStage>,
    contexts: &'a BTreeSet<BuildContext>,
    /// Bindings, by identifier
    bindings: BTreeMap<String, String>,
    bases: HashMap<String, Base>,
    /// The layers of the images bases are `FROM`, when these are to be built whole: else only
    /// their toolchain is taken
    images: Option<&'a HashMap<String, Layers>>,
}

/// A Nix expression evaluating to `target`'s files, as the exporter would see them.
pub(super) fn translate(
    containerfile: &str,
    target: &str,
    contexts: &BTreeSet<BuildContext>,
    lib: &Utf8Path,
    nixpkgs: &str,
    images: Option<&HashMap<String, Layers>>,
) -> Result<String> {
    let mut t = Translator {
        args: global_args(containerfile),
        stages: parse(containerfile)?,
        contexts,
        bindings: [].into(),
        bases: [].into(),
        images,
    };
    let root = t.node(target)?;
    let mut expr =
        format!("let\n  g = import {} {{ nixpkgs = {nixpkgs}; }};\n", nix_str(lib.as_str()));
    for (name, binding) in &t.bindings {
        expr.push_str(&format!("  {name} = {binding};\n"));
    }
    expr.push_str(&format!("in\n{root}\n"));
    Ok(expr)
}

impl Translator<'_> {
    fn stage(&self, name: &str) -> Result<&ParsedStage> {
        self.stages.get(name).ok_or_else(|| anyhow!("No stage {name:?} in Containerfile"))
    }

    /// What a mount's `from=` reads from: a Nix string of a store path
    fn source_of(&mut self, from: &str, source: Option<&str>) -> Result<String> {
        let source = source.unwrap_or("");
        if let Some(BuildContext { uri, .. }) =
            self.contexts.iter().find(|c| c.name.as_str() == from)
        {
            let path = format!("{uri}{source}");
            return Ok(format!(
                "builtins.path {{ path = {}; name = \"source\"; }}",
                nix_str(path.trim_end_matches('/'))
            ));
        }
        if self.stage(from)?.from != "scratch" {
            return self.taken(from, source);
        }
        let node = self.node(from)?;
        Ok(format!("\"${{{node}}}{}\"", source.trim_end_matches('/')))
    }

    /// Only `path` of RUN stage `from` (e.g. sources its build script wrote to, see
    /// `$CARGOGREEN_PKG_<expr>_WRITABLE`): a Nix string of a store path
    fn taken(&mut self, from: &str, path: &str) -> Result<String> {
        let path = path.trim_end_matches('/');
        let Some((pivot, file)) = path.rsplit_once('/').filter(|(_, file)| !file.is_empty()) else {
            bail!("Unsupported mount of {from:?}: not of one of its paths")
        };
        let id = ident(&format!("{from}{path}"));
        if !self.bindings.contains_key(&id) {
            let copies = [format!(
                "{{ pivot = {}; path = {}; }}",
                nix_str(if pivot.is_empty() { "/" } else { pivot }),
                nix_str(file)
            )];
            let binding = self.run(from, id.trim_start_matches("s_"), &copies)?;
            let _ = self.bindings.insert(id.clone(), binding);
        }
        Ok(format!("\"${{{id}}}/{file}\""))
    }

    /// The identifier of a stage made into a derivation
    fn node(&mut self, name: &str) -> Result<String> {
        let id = ident(name);
        if self.bindings.contains_key(&id) {
            return Ok(id);
        }
        let stage = self.stage(name)?;
        if stage.from != "scratch" {
            bail!("Unsupported target stage {name:?}: not FROM scratch")
        }
        let binding = match stage.instrs.as_slice() {
            [Instr::Add { flags, src, dst }] if dst == "/" && src.ends_with(".crate") => {
                add(flags, &expand(src, &self.args)?)?
            }
            [Instr::Add { flags, src, dst }] if dst == "/" && !is_checksummed(flags) => {
                add(flags, &expand(src, &self.args)?)?
            }
            instrs if instrs.iter().all(|i| matches!(i, Instr::Add { .. } | Instr::Arg(..))) => {
                self.downloads(name, instrs)?
            }
            [Instr::Copy { flags, srcs, dst }] if dst == "/" => {
                let flags = flags.clone();
                let srcs = srcs.clone();
                self.copy(name, &flags, &srcs)?
            }
            instrs
                if instrs.iter().any(|i| matches!(i, Instr::Copy { .. }))
                    && instrs.iter().all(|i| matches!(i, Instr::Copy { .. } | Instr::Arg(..))) =>
            {
                let instrs = instrs.to_vec();
                self.copies(name, &instrs)?
            }
            _ => bail!("Unsupported stage {name:?}"),
        };
        let _ = self.bindings.insert(id.clone(), binding);
        Ok(id)
    }

    fn copy(&mut self, name: &str, flags: &[String], srcs: &[String]) -> Result<String> {
        let mut from = None;
        let mut parents = false;
        for flag in flags {
            match flag.as_str() {
                "--link" => {}
                "--parents" => parents = true,
                _ => match flag.strip_prefix("--from=") {
                    Some(stage) => from = Some(stage.to_owned()),
                    None => bail!("Unsupported COPY flag {flag:?} in {name:?}"),
                },
            }
        }
        let Some(from) = from else {
            bail!("Unsupported COPY in {name:?}: only COPY --from=<stage>")
        };
        // To `/`: a directory gives its contents, a file itself (e.g. challenges' answers)
        let plain = |src: &String| format!("{{ src = {}; }}", nix_str(src.trim_end_matches('/')));
        let copies: Vec<_> = srcs
            .iter()
            .map(|src| match src.split_once("/./") {
                _ if !parents => Ok(plain(src)),
                Some((pivot, path)) => Ok(format!(
                    "{{ pivot = {}; path = {}; }}",
                    nix_str(if pivot.is_empty() { "/" } else { pivot }),
                    nix_str(path)
                )),
                None => bail!("Unsupported COPY source {src:?} in {name:?}: no /./ pivot"),
            })
            .collect::<Result<_>>()?;
        self.run(&from, name, &copies)
    }

    fn run(&mut self, stage_name: &str, name: &str, copies: &[String]) -> Result<String> {
        let stage = self.stage(stage_name)?;
        let from = stage.from.clone();
        let instrs = stage.instrs.clone();
        let base = self.base(&from)?;
        let mut env = base.env.clone();
        let on = format!("{} = {};", if base.whole { "base" } else { "rust" }, base.id);

        let mut workdirs = vec![];
        let mut adds = vec![];
        let mut run = None;
        for instr in &instrs {
            match instr {
                Instr::Env(kvs) => {
                    for (k, v) in kvs {
                        let v = expand(v, &env)?;
                        let _ = env.insert(k.clone(), v);
                    }
                }
                Instr::Workdir(dir) => {
                    let dir = expand(dir, &env)?;
                    let dir = match workdirs.last() {
                        Some(last) if !dir.starts_with('/') => format!("{last}/{dir}"),
                        _ => dir,
                    };
                    workdirs.push(dir);
                }
                Instr::Run { .. } if run.is_some() => {
                    bail!("Unsupported stage {stage_name:?}: more than one RUN")
                }
                Instr::Run { network, mounts, script } => run = Some((*network, mounts, script)),
                // Files the RUN may write to, and that the stage keeps
                Instr::Copy { flags, srcs, dst } if run.is_none() => {
                    let mut from = None;
                    for flag in flags {
                        match flag.strip_prefix("--from=") {
                            Some(stage) => from = Some(stage),
                            None if flag == "--link" => {}
                            None => bail!("Unsupported COPY flag {flag:?} in {stage_name:?}"),
                        }
                    }
                    let Some(from) = from else {
                        bail!("Unsupported COPY in {stage_name:?}: only COPY --from=<stage>")
                    };
                    let dst = nix_str(&expand(dst, &env)?);
                    for src in srcs {
                        let src = self.source_of(from, Some(&expand(src, &env)?))?;
                        adds.push(format!("{{ src = {src}; dst = {dst}; }}"));
                    }
                }
                Instr::Other | Instr::Shell(_) | Instr::Arg(..) => {}
                _ => bail!("Unsupported instruction in {stage_name:?}"),
            }
        }
        let Some((network, mounts, script)) = run else {
            bail!("Unsupported stage {stage_name:?}: no RUN")
        };
        if network {
            warn!("{stage_name} would RUN with network access: Nix builds have none");
        }
        if workdirs.is_empty() {
            workdirs.push("/".to_owned());
        }

        let mut ms = vec![];
        for Mount { from, source, dst, rw } in mounts {
            let source = source.as_deref().map(|source| expand(source, &env)).transpose()?;
            let src = self.source_of(from, source.as_deref())?;
            let dst = nix_str(&expand(dst, &env)?);
            let rw = if *rw { " rw = true;" } else { "" };
            ms.push(format!("{{ src = {src}; dst = {dst};{rw} }}"));
        }

        let env = env
            .iter()
            .map(|(k, v)| format!("{} = {};", nix_str(k), nix_str(v)))
            .collect::<Vec<_>>()
            .join(" ");
        let adds = if adds.is_empty() {
            String::new()
        } else {
            format!("\n    adds = [\n      {}\n    ];", adds.join("\n      "))
        };
        Ok(format!(
            "g.run {{\n    name = {name};\n    {on}\n    env = {{ {env} }};\n    workdirs = [ {workdirs} ];{adds}\n    mounts = [\n      {mounts}\n    ];\n    script = {script};\n    copies = [ {copies} ];\n  }}",
            name = nix_str(name),
            workdirs = workdirs.iter().map(|w| nix_str(w)).collect::<Vec<_>>().join(" "),
            mounts = ms.join("\n      "),
            script = nix_str(script),
            copies = copies.join(" "),
        ))
    }

    /// A Rust base: built whole when its image's layers are given, else only its ENVs and the
    /// toolchain it `COPY`s from what it `ADD`s are kept
    fn base(&mut self, name: &str) -> Result<&Base> {
        if !self.bases.contains_key(name) {
            let stage = self.stage(name)?;
            if stage.from == "scratch" || self.stages.contains_key(&stage.from) {
                bail!("Unsupported base {name:?}: not FROM an image")
            }
            if self.images.is_some() {
                let base = self.whole_base(name)?;
                let _ = self.bases.insert(name.to_owned(), base);
                return Ok(&self.bases[name]);
            }
            let mut env: BTreeMap<_, _> = [("PATH".to_owned(), IMAGE_PATH.to_owned())].into();
            let mut dists = BTreeSet::new();
            for instr in &stage.instrs {
                match instr {
                    Instr::Env(kvs) => {
                        for (k, v) in kvs {
                            let v = expand(v, &env)?;
                            let _ = env.insert(k.clone(), v);
                        }
                    }
                    Instr::Copy { flags, .. } => {
                        dists.extend(flags.iter().filter_map(|f| f.strip_prefix("--from=")));
                    }
                    _ => {}
                }
            }
            let Some(toolchain) = env.get("RUSTUP_TOOLCHAIN") else {
                bail!("No RUSTUP_TOOLCHAIN in base {name:?}")
            };
            let toolchain = self.toolchain(toolchain, &dists)?;
            let id = format!("{}_toolchain", ident(name));
            let _ = self.bindings.insert(id.clone(), toolchain);
            let _ = self.bases.insert(name.to_owned(), Base { whole: false, id, env });
        }
        Ok(&self.bases[name])
    }

    /// A base made of its image's layers then its RUNs (which mustn't need network) and COPYs
    fn whole_base(&mut self, name: &str) -> Result<Base> {
        let stage = self.stage(name)?;
        let (from, instrs) = (stage.from.clone(), stage.instrs.clone());
        let images = self.images.ok_or_else(|| anyhow!("No images"))?;
        let Some(Layers { blobs, repo, digests, env }) = images.get(&from) else {
            bail!("No layers of {from} for base {name:?}")
        };
        let mut env: BTreeMap<String, String> = env.iter().cloned().collect();
        if !env.contains_key("PATH") {
            let _ = env.insert("PATH".to_owned(), IMAGE_PATH.to_owned());
        }
        let mut shell = vec!["/bin/sh".to_owned(), "-c".to_owned()];
        let mut steps = vec![];
        for instr in &instrs {
            match instr {
                Instr::Shell(sh) => shell.clone_from(sh),
                Instr::Env(kvs) => {
                    for (k, v) in kvs {
                        let v = expand(v, &env)?;
                        let _ = env.insert(k.clone(), v);
                    }
                }
                Instr::Run { network: true, .. } => {
                    bail!("Base {name:?} would RUN with network access: Nix builds have none")
                }
                Instr::Run { network: false, mounts, script } => {
                    let mut ms = vec![];
                    for Mount { from, source, dst, rw: _ } in mounts {
                        let source = source.as_deref().map(|s| expand(s, &env)).transpose()?;
                        let src = self.source_of(from, source.as_deref())?;
                        ms.push(format!(
                            "{{ src = {src}; dst = {}; }}",
                            nix_str(&expand(dst, &env)?)
                        ));
                    }
                    steps.push(format!(
                        "{{ run = {{ env = {{ {} }}; shell = [ {} ]; mounts = [ {} ]; script = {}; }}; }}",
                        attrs(&env),
                        shell.iter().map(|s| nix_str(s)).collect::<Vec<_>>().join(" "),
                        ms.join(" "),
                        nix_str(script),
                    ));
                }
                Instr::Copy { flags, srcs, dst } => {
                    steps.push(self.copy_step(name, flags, srcs, dst, &env)?);
                }
                Instr::Arg(..) | Instr::Other => {}
                Instr::Add { .. } | Instr::Workdir(_) => {
                    bail!("Unsupported instruction in base {name:?}")
                }
            }
        }

        let blobs = digests
            .iter()
            .map(|digest| {
                let Some(hex) = digest.strip_prefix("sha256:") else {
                    bail!("Unsupported digest {digest:?} of {from}")
                };
                Ok(format!(
                    "(g.blob {{ url = {}; repo = {}; sha256 = {}; }})",
                    nix_str(&format!("{blobs}/{digest}")),
                    nix_str(repo),
                    nix_str(hex)
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let image_id = format!("{}_image", ident(name));
        let image_name =
            from.rsplit(':').next().unwrap_or_default().chars().take(12).collect::<String>();
        let _ = self.bindings.insert(
            image_id.clone(),
            format!(
                "g.image {{ name = {}; blobs = [ {} ]; }}",
                nix_str(&image_name),
                blobs.join(" ")
            ),
        );
        let id = ident(name);
        let _ = self.bindings.insert(
            id.clone(),
            format!(
                "g.base {{\n    name = {};\n    image = {image_id};\n    steps = [\n      {}\n    ];\n  }}",
                nix_str(name),
                steps.join("\n      ")
            ),
        );
        Ok(Base { whole: true, id, env })
    }

    /// A `{ copy = ...; }` step, of what a stage FROM scratch has
    fn copy_step(
        &mut self,
        name: &str,
        flags: &[String],
        srcs: &[String],
        dst: &str,
        env: &BTreeMap<String, String>,
    ) -> Result<String> {
        let (mut from, mut chmod, mut excludes) = (None, None, vec![]);
        for flag in flags {
            if flag == "--link" {
            } else if let Some(stage) = flag.strip_prefix("--from=") {
                from = Some(stage);
            } else if let Some(mode) = flag.strip_prefix("--chmod=") {
                chmod = Some(mode);
            } else if let Some(exclude) = flag.strip_prefix("--exclude=") {
                excludes.push(nix_str(exclude));
            } else {
                bail!("Unsupported COPY flag {flag:?} in {name:?}")
            }
        }
        let Some(from) = from else {
            bail!("Unsupported COPY in {name:?}: only COPY --from=<stage>")
        };
        if self.stage(from)?.from != "scratch" {
            bail!("Unsupported COPY in {name:?}: not from a stage FROM scratch")
        }
        let node = self.node(from)?;
        let mut ss = vec![];
        for src in srcs {
            let src = expand(src, env)?;
            if src.contains(|c: char| c.is_whitespace() || "'\"$`;&|".contains(c)) {
                bail!("Unsupported COPY source {src:?} in {name:?}")
            }
            ss.push(format!("\"${{{node}}}{src}\""));
        }
        let chmod = chmod.map(|m| format!(" chmod = {};", nix_str(m))).unwrap_or_default();
        Ok(format!(
            "{{ copy = {{ srcs = [ {} ]; dst = {};{chmod} excludes = [ {} ]; }}; }}",
            ss.join(" "),
            nix_str(&expand(dst, env)?),
            excludes.join(" "),
        ))
    }

    /// A stage of `COPY --from=<stage FROM scratch>`s (e.g. what merges `debs-<h>-<i>`s, as a stage
    /// gets too many layers with every package)
    fn copies(&mut self, name: &str, instrs: &[Instr]) -> Result<String> {
        let args = self.args.clone();
        let mut steps = vec![];
        for instr in instrs {
            if let Instr::Copy { flags, srcs, dst } = instr {
                steps.push(self.copy_step(name, flags, srcs, dst, &args)?);
            }
        }
        Ok(format!("g.copies {{ name = {}; steps = [ {} ]; }}", nix_str(name), steps.join(" ")))
    }

    /// A stage of `ADD --checksum=sha256:<hex> [--unpack] <url> <dst>`s
    fn downloads(&self, name: &str, instrs: &[Instr]) -> Result<String> {
        let mut files = vec![];
        // Global ARGs' defaults are what these expand
        for instr in instrs.iter().filter(|i| !matches!(i, Instr::Arg(..))) {
            let Instr::Add { flags, src, dst } = instr else { bail!("Unsupported stage {name:?}") };
            let Some(sha256) = flags.iter().find_map(|f| f.strip_prefix("--checksum=sha256:"))
            else {
                bail!("Unsupported ADD {src:?} in {name:?}: no checksum")
            };
            if let Some(flag) = flags.iter().find(|f| {
                !(f.starts_with("--checksum=") || ["--link", "--unpack"].contains(&f.as_str()))
            }) {
                bail!("Unsupported ADD flag {flag:?} in {name:?}")
            }
            let url = expand(src, &self.args)?;
            files.push(format!(
                "{{ url = {}; sha256 = {}; dst = {}; file = {}; unpack = {}; }}",
                nix_str(&url),
                nix_str(sha256),
                nix_str(dst),
                nix_str(&url_basename(&url)?),
                flags.iter().any(|f| f == "--unpack"),
            ));
        }
        Ok(format!("g.adds {{ name = {}; files = [ {} ]; }}", nix_str(name), files.join(" ")))
    }

    /// Toolchain `name`, made of the distribution archives that `dists` stages `ADD`
    fn toolchain(&self, name: &str, dists: &BTreeSet<&str>) -> Result<String> {
        let mut srcs = vec![];
        for dist in dists {
            let stage = self.stage(dist)?;
            for instr in &stage.instrs {
                let Instr::Add { flags, src, .. } = instr else { continue };
                let Some(sha256) = flags.iter().find_map(|f| f.strip_prefix("--checksum=sha256:"))
                else {
                    bail!("Unsupported ADD {src:?} in {dist:?}: no checksum")
                };
                let url = expand(src, &self.args)?;
                srcs.push(format!("{{ url = {}; sha256 = {}; }}", nix_str(&url), nix_str(sha256)));
            }
        }
        if srcs.is_empty() {
            bail!("No toolchain archives ADDed for {name:?}")
        }
        Ok(format!("g.toolchain {{ name = {}; srcs = [ {} ]; }}", nix_str(name), srcs.join(" ")))
    }
}

/// `{ "k" = "v"; ... }` contents
fn attrs(env: &BTreeMap<String, String>) -> String {
    env.iter()
        .map(|(k, v)| format!("{} = {};", nix_str(k), nix_str(v)))
        .collect::<Vec<_>>()
        .join(" ")
}

#[must_use]
fn is_checksummed(flags: &[String]) -> bool {
    flags.iter().any(|f| f.starts_with("--checksum="))
}

fn add(flags: &[String], src: &str) -> Result<String> {
    if let Some(sha256) = flags.iter().find_map(|f| f.strip_prefix("--checksum=sha256:")) {
        if !flags.iter().any(|f| f == "--unpack") {
            bail!("Unsupported ADD {src:?}: not unpacked")
        }
        return Ok(format!("g.crate {{ url = {}; sha256 = {}; }}", nix_str(src), nix_str(sha256)));
    }
    if flags.iter().any(|f| f == "--keep-git-dir=false")
        && let Some((url, rev)) = src.rsplit_once('#')
    {
        return Ok(format!(
            "builtins.fetchGit {{ url = {}; rev = {}; allRefs = true; submodules = true; }}",
            nix_str(url),
            nix_str(rev)
        ));
    }
    bail!("Unsupported ADD {src:?}")
}

#[cfg(test)]
mod tests {
    use super::{add, nix_str, translate};
    use crate::{md::BuildContext, registry::Layers, stage::Stage};

    const CONTAINERFILE: &str = r#"# syntax=docker.io/docker/dockerfile:1
ARG SOURCE_DATE_EPOCH=8
ARG RUSTUP_DIST_SERVER=https://static.rust-lang.org
FROM scratch AS rust-dist-b7e3795638f20772
ARG RUSTUP_DIST_SERVER
ADD --link --unpack --checksum=sha256:8e17 $RUSTUP_DIST_SERVER/dist/2026-03-05/cargo-1.94.0-x86_64-unknown-linux-gnu.tar.xz /
ADD --link --unpack --checksum=sha256:dd33 $RUSTUP_DIST_SERVER/dist/2026-03-05/rust-std-1.94.0-x86_64-unknown-linux-gnu.tar.xz /
ADD --link --unpack --checksum=sha256:31a0 $RUSTUP_DIST_SERVER/dist/2026-03-05/rustc-1.94.0-x86_64-unknown-linux-gnu.tar.xz /

FROM --platform=$BUILDPLATFORM docker.io/tonistiigi/xx:1.6.1@sha256:9234 AS xx
FROM --platform=$BUILDPLATFORM docker.io/library/debian:trixie-slim@sha256:cedb AS rust-0911c90d14888a10
SHELL ["/bin/sh", "-eux", "-c"]
ARG TARGETPLATFORM
RUN \
  --mount=from=xx,src=/usr/bin/xx-apt,dst=/usr/bin/xx-apt-get \
  <<'EOR'
xx-apt-get update && DEBIAN_FRONTEND=noninteractive xx-apt-get satisfy --no-install-recommends -y ca-certificates gcc libc6-dev
EOR
ENV       CARGO_HOME=/usr/local/cargo \
         RUSTUP_HOME=/usr/local/rustup \
    RUSTUP_TOOLCHAIN=1.94.0-x86_64-unknown-linux-gnu \
               CARGO=/usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/bin/cargo \
               RUSTC=/usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/bin/rustc \
                PATH=/usr/local/cargo/bin:$PATH
COPY --link --from=rust-dist-b7e3795638f20772 --chmod=a+w --exclude=manifest.in /cargo-1.94.0-x86_64-unknown-linux-gnu/cargo* /usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/
COPY --link --from=rust-dist-b7e3795638f20772 --chmod=a+w --exclude=manifest.in /rustc-1.94.0-x86_64-unknown-linux-gnu/rustc* /usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/
RUN --network=none <<'EOR'
mkdir -p $CARGO_HOME/bin
EOR
FROM scratch AS cratesio-memchr-2.7.6
ADD --chown=0:0 --unpack --checksum=sha256:f52b \
  https://static.crates.io/crates/memchr/memchr-2.7.6.crate /
FROM rust-0911c90d14888a10 AS dep-n-memchr-2.7.6-71b71c3175d9b595
WORKDIR /target/release/deps
RUN --network=none \
  --mount=from=cratesio-memchr-2.7.6,src=/memchr-2.7.6,dst=$CARGO_HOME/registry/src/index.crates.io-1949cf8c6b5b557f/memchr-2.7.6 \
  <<'EOR'
export \
  CARGO_PKG_DESCRIPTION=Provides' "${x}"
' \
  CARGOGREEN=1
rustc --crate-name=memchr $CARGO_HOME/registry/src/index.crates.io-1949cf8c6b5b557f/memchr-2.7.6/src/lib.rs \
  1>../1 2>../2 || echo $? >../_
EOR
FROM scratch AS out-71b71c3175d9b595
COPY --link --parents --from=dep-n-memchr-2.7.6-71b71c3175d9b595 /target/release/./deps /target/release/./[_12] /

FROM rust-0911c90d14888a10 AS dep-n-mycrate-0.1.0-3333333333333333
WORKDIR /target/release/deps
WORKDIR /home/u/wrk
RUN --network=none \
  --mount=from=out-71b71c3175d9b595,dst=/target/release/deps/libmemchr-71b71c3175d9b595.rmeta,src=/deps/libmemchr-71b71c3175d9b595.rmeta \
  --mount=from=cwd-3333333333333333,dst=/home/u/wrk/src,src=/src,rw \
  <<'EOR'
rustc --crate-name=mycrate src/main.rs \
  1>/target/release/1 2>/target/release/2 || echo $? >/target/release/_
EOR
FROM scratch AS out-3333333333333333
COPY --link --parents --from=dep-n-mycrate-0.1.0-3333333333333333 /target/release/./deps /target/release/./[_12] /
"#;

    #[test]
    fn a_crate_and_its_deps() {
        let contexts = [BuildContext {
            name: Stage::local("3333333333333333".into()),
            uri: "/home/u/wrk".into(),
        }]
        .into();
        let expr = translate(
            CONTAINERFILE,
            "out-3333333333333333",
            &contexts,
            "/lib.nix".into(),
            "NIXPKGS",
            None,
        )
        .unwrap();
        assert_snapshots_eq!(
            expr,
            snapbox::str![[r#"
let
  g = import "/lib.nix" { nixpkgs = NIXPKGS; };
  s_cratesio-memchr-2_7_6 = g.crate { url = "https://static.crates.io/crates/memchr/memchr-2.7.6.crate"; sha256 = "f52b"; };
  s_out-3333333333333333 = g.run {
    name = "out-3333333333333333";
    rust = s_rust-0911c90d14888a10_toolchain;
    env = { "CARGO" = "/usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/bin/cargo"; "CARGO_HOME" = "/usr/local/cargo"; "PATH" = "/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"; "RUSTC" = "/usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/bin/rustc"; "RUSTUP_HOME" = "/usr/local/rustup"; "RUSTUP_TOOLCHAIN" = "1.94.0-x86_64-unknown-linux-gnu"; };
    workdirs = [ "/target/release/deps" "/home/u/wrk" ];
    mounts = [
      { src = "${s_out-71b71c3175d9b595}/deps/libmemchr-71b71c3175d9b595.rmeta"; dst = "/target/release/deps/libmemchr-71b71c3175d9b595.rmeta"; }
      { src = builtins.path { path = "/home/u/wrk/src"; name = "source"; }; dst = "/home/u/wrk/src"; rw = true; }
    ];
    script = "rustc --crate-name=mycrate src/main.rs \\\n  1>/target/release/1 2>/target/release/2 || echo $? >/target/release/_\n";
    copies = [ { pivot = "/target/release"; path = "deps"; } { pivot = "/target/release"; path = "[_12]"; } ];
  };
  s_out-71b71c3175d9b595 = g.run {
    name = "out-71b71c3175d9b595";
    rust = s_rust-0911c90d14888a10_toolchain;
    env = { "CARGO" = "/usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/bin/cargo"; "CARGO_HOME" = "/usr/local/cargo"; "PATH" = "/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"; "RUSTC" = "/usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/bin/rustc"; "RUSTUP_HOME" = "/usr/local/rustup"; "RUSTUP_TOOLCHAIN" = "1.94.0-x86_64-unknown-linux-gnu"; };
    workdirs = [ "/target/release/deps" ];
    mounts = [
      { src = "${s_cratesio-memchr-2_7_6}/memchr-2.7.6"; dst = "/usr/local/cargo/registry/src/index.crates.io-1949cf8c6b5b557f/memchr-2.7.6"; }
    ];
    script = "export \\\n  CARGO_PKG_DESCRIPTION=Provides' \"\${x}\"\n' \\\n  CARGOGREEN=1\nrustc --crate-name=memchr $CARGO_HOME/registry/src/index.crates.io-1949cf8c6b5b557f/memchr-2.7.6/src/lib.rs \\\n  1>../1 2>../2 || echo $? >../_\n";
    copies = [ { pivot = "/target/release"; path = "deps"; } { pivot = "/target/release"; path = "[_12]"; } ];
  };
  s_rust-0911c90d14888a10_toolchain = g.toolchain { name = "1.94.0-x86_64-unknown-linux-gnu"; srcs = [ { url = "https://static.rust-lang.org/dist/2026-03-05/cargo-1.94.0-x86_64-unknown-linux-gnu.tar.xz"; sha256 = "8e17"; } { url = "https://static.rust-lang.org/dist/2026-03-05/rust-std-1.94.0-x86_64-unknown-linux-gnu.tar.xz"; sha256 = "dd33"; } { url = "https://static.rust-lang.org/dist/2026-03-05/rustc-1.94.0-x86_64-unknown-linux-gnu.tar.xz"; sha256 = "31a0"; } ]; };
in
s_out-3333333333333333

"#]]
        );
    }

    #[test]
    fn challenges_answers() {
        let containerfile = format!(
            "{CONTAINERFILE}\nFROM rust-0911c90d14888a10 AS challenges-1111111111111111\nRUN --network=none <<'EOR'\nmkdir /answers\nEOR\n\nFROM scratch AS answers-1111111111111111\nCOPY --link --from=challenges-1111111111111111 /answers/ /\n"
        );
        let expr = translate(
            &containerfile,
            "answers-1111111111111111",
            &[].into(),
            "/lib.nix".into(),
            "N",
            None,
        )
        .unwrap();
        assert!(expr.contains(r#"copies = [ { src = "/answers"; } ];"#), "{expr}");
    }

    #[test]
    fn writable_sources() {
        let containerfile = format!(
            "{CONTAINERFILE}\nFROM rust-0911c90d14888a10 AS run-z-memchr-2.7.6-4444444444444444\nWORKDIR /target/release/build/memchr-4444444444444444/out\nCOPY --link --from=cratesio-memchr-2.7.6 /memchr-2.7.6 $CARGO_HOME/registry/src/memchr-2.7.6\nRUN --network=none <<'EOR'\ntouch $CARGO_HOME/registry/src/memchr-2.7.6/written\nEOR\n\nFROM rust-0911c90d14888a10 AS dep-n-memchr-2.7.6-5555555555555555\nWORKDIR /target/release/deps\nRUN --network=none \\\n  --mount=from=run-z-memchr-2.7.6-4444444444444444,src=$CARGO_HOME/registry/src/memchr-2.7.6,dst=$CARGO_HOME/registry/src/memchr-2.7.6,rw \\\n  <<'EOR'\nrustc\nEOR\nFROM scratch AS out-5555555555555555\nCOPY --link --parents --from=dep-n-memchr-2.7.6-5555555555555555 /target/release/./deps /\n"
        );
        let expr = translate(
            &containerfile,
            "out-5555555555555555",
            &[].into(),
            "/lib.nix".into(),
            "N",
            None,
        )
        .unwrap();
        // The RUN writing to its sources gets them copied in
        assert!(expr.contains(r#"adds = [
      { src = "${s_cratesio-memchr-2_7_6}/memchr-2.7.6"; dst = "/usr/local/cargo/registry/src/memchr-2.7.6"; }
    ];"#), "{expr}");
        // What reads them gets them from that RUN, only them
        let taken =
            "s_run-z-memchr-2_7_6-4444444444444444_usr_local_cargo_registry_src_memchr-2_7_6";
        assert!(expr.contains(&format!(r#"{{ src = "${{{taken}}}/memchr-2.7.6"; dst = "/usr/local/cargo/registry/src/memchr-2.7.6"; rw = true; }}"#)), "{expr}");
        assert!(
            expr.contains(&format!(
                r#"{taken} = g.run {{
    name = "run-z-memchr-2_7_6-4444444444444444_usr_local_cargo_registry_src_memchr-2_7_6";"#
            )),
            "{expr}"
        );
        assert!(expr.contains(r#"copies = [ { pivot = "/usr/local/cargo/registry/src"; path = "memchr-2.7.6"; } ];"#), "{expr}");
    }

    /// A base installing pinned packages, offline
    const PINNED: &str = r#"# syntax=docker.io/docker/dockerfile:1
ARG SOURCE_DATE_EPOCH=8
ARG RUSTUP_DIST_SERVER=https://static.rust-lang.org
FROM scratch AS rust-dist-b7e3795638f20772
ARG RUSTUP_DIST_SERVER
ADD --link --unpack --checksum=sha256:8e17 $RUSTUP_DIST_SERVER/dist/2026-03-05/cargo-1.94.0-x86_64-unknown-linux-gnu.tar.xz /
FROM scratch AS debs-b142861d8da1c77c
ADD --checksum=sha256:8f86 https://snapshot.debian.org/archive/debian-security/20260421T000000Z/pool/updates/main/o/openssl/openssl_3.5.5-1%7edeb13u2_amd64.deb /debs/
FROM --platform=$BUILDPLATFORM docker.io/library/debian:trixie-slim@sha256:cedb AS rust-5f3623ca84b7393a
SHELL ["/bin/sh", "-eux", "-c"]
RUN --network=none \
  --mount=from=debs-b142861d8da1c77c,src=/debs,dst=/debs \
  <<'EOR'
DEBIAN_FRONTEND=noninteractive apt-get install -qq -y --no-install-recommends /debs/*.deb >/dev/null
EOR
ENV CARGO_HOME=/usr/local/cargo \
    RUSTUP_HOME=/usr/local/rustup \
    RUSTUP_TOOLCHAIN=1.94.0-x86_64-unknown-linux-gnu \
    PATH=/usr/local/cargo/bin:$PATH
COPY --link --from=rust-dist-b7e3795638f20772 --chmod=a+w --exclude=manifest.in /cargo-1.94.0-x86_64-unknown-linux-gnu/cargo* /usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/
RUN --network=none <<'EOR'
mkdir -p $CARGO_HOME/bin
EOR
FROM scratch AS cratesio-memchr-2.7.6
ADD --chown=0:0 --unpack --checksum=sha256:f52b https://static.crates.io/crates/memchr/memchr-2.7.6.crate /
FROM rust-5f3623ca84b7393a AS dep-n-memchr-2.7.6-71b71c3175d9b595
WORKDIR /target/release/deps
RUN --network=none \
  --mount=from=cratesio-memchr-2.7.6,src=/memchr-2.7.6,dst=$CARGO_HOME/registry/src/index.crates.io-1949cf8c6b5b557f/memchr-2.7.6 \
  <<'EOR'
rustc --crate-name=memchr $CARGO_HOME/registry/src/index.crates.io-1949cf8c6b5b557f/memchr-2.7.6/src/lib.rs
EOR
FROM scratch AS out-71b71c3175d9b595
COPY --link --parents --from=dep-n-memchr-2.7.6-71b71c3175d9b595 /target/release/./deps /target/release/./[_12] /
"#;

    #[test]
    fn bases_needing_no_network_are_built_whole() {
        let (contexts, target) = ([].into(), "out-71b71c3175d9b595");
        let from = "docker.io/library/debian:trixie-slim@sha256:cedb";
        let layers = Layers {
            blobs: "https://mirror.gcr.io/v2/library/debian/blobs".to_owned(),
            repo: "library/debian".to_owned(),
            digests: vec!["sha256:aaaa".to_owned()],
            env: vec![("PATH".to_owned(), "/usr/bin:/bin".to_owned())],
        };
        let images = [(from.to_owned(), layers)].into();
        let expr =
            translate(PINNED, target, &contexts, "/lib.nix".into(), "N", Some(&images)).unwrap();
        let has = |part: &str| assert!(expr.contains(part), "{part}\nnot in:\n{expr}");
        has(
            r#"g.image { name = "cedb"; blobs = [ (g.blob { url = "https://mirror.gcr.io/v2/library/debian/blobs/sha256:aaaa"; repo = "library/debian"; sha256 = "aaaa"; }) ]; }"#,
        );
        has("g.base {\n    name = \"rust-5f3623ca84b7393a\";");
        // Debian packages, named as BuildKit names what it ADDs into a directory
        has(r#"file = "openssl_3.5.5-1~deb13u2_amd64.deb"; unpack = false;"#);
        has(r#"{ src = "${s_debs-b142861d8da1c77c}/debs"; dst = "/debs"; }"#);
        // The toolchain, at the global ARG's default
        has(
            r#"url = "https://static.rust-lang.org/dist/2026-03-05/cargo-1.94.0-x86_64-unknown-linux-gnu.tar.xz"; sha256 = "8e17"; dst = "/"; file = "cargo-1.94.0-x86_64-unknown-linux-gnu.tar.xz"; unpack = true;"#,
        );
        has(
            r#"{ copy = { srcs = [ "${s_rust-dist-b7e3795638f20772}/cargo-1.94.0-x86_64-unknown-linux-gnu/cargo*" ]; dst = "/usr/local/rustup/toolchains/1.94.0-x86_64-unknown-linux-gnu/"; chmod = "a+w"; excludes = [ "manifest.in" ]; }; }"#,
        );
        // The image's PATH, then the base's ENVs
        has(r#""PATH" = "/usr/local/cargo/bin:/usr/bin:/bin";"#);
        has("g.run {\n    name = \"out-71b71c3175d9b595\";\n    base = s_rust-5f3623ca84b7393a;");
        assert!(!expr.contains("g.toolchain"), "{expr}");

        // Without layers: only the toolchain is taken
        let expr = translate(PINNED, target, &contexts, "/lib.nix".into(), "N", None).unwrap();
        assert!(expr.contains("rust = s_rust-5f3623ca84b7393a_toolchain;"), "{expr}");
        assert!(!expr.contains("g.base {"), "{expr}");

        // A RUN with network can't make BuildKit's bits
        let online = PINNED
            .replace("RUN --network=none \\\n  --mount=from=debs", "RUN \\\n  --mount=from=debs");
        assert_ne!(online, PINNED);
        let err = translate(&online, target, &contexts, "/lib.nix".into(), "N", Some(&images));
        assert!(err.unwrap_err().to_string().contains("would RUN with network access"));

        // Many packages get split across stages (of not too many layers each), then merged
        let split = PINNED.replace(
            "FROM scratch AS debs-b142861d8da1c77c\n",
            "FROM scratch AS debs-b142861d8da1c77c-0\n",
        );
        let split = split.replace(
            "FROM --platform=$BUILDPLATFORM",
            "FROM scratch AS debs-b142861d8da1c77c-1\n\
             ADD --checksum=sha256:0a0b https://snapshot.debian.org/pool/main/p/pkgconf/pkgconf_1_amd64.deb /debs/\n\
             FROM scratch AS debs-b142861d8da1c77c\n\
             COPY --link --from=debs-b142861d8da1c77c-0 /debs/ /debs/\n\
             COPY --link --from=debs-b142861d8da1c77c-1 /debs/ /debs/\n\
             FROM --platform=$BUILDPLATFORM",
        );
        let expr =
            translate(&split, target, &contexts, "/lib.nix".into(), "N", Some(&images)).unwrap();
        assert!(
            expr.contains(r#"g.copies { name = "debs-b142861d8da1c77c"; steps = [ { copy = { srcs = [ "${s_debs-b142861d8da1c77c-0}/debs/" ]; dst = "/debs/"; excludes = [  ]; }; } { copy = { srcs = [ "${s_debs-b142861d8da1c77c-1}/debs/" ]; dst = "/debs/"; excludes = [  ]; }; } ]; }"#),
            "{expr}"
        );
        assert!(expr.contains(r#"file = "pkgconf_1_amd64.deb";"#), "{expr}");
    }

    #[test]
    fn unsupported_stages_are_errors() {
        let contexts = [].into();
        let err = |target| {
            translate(CONTAINERFILE, target, &contexts, "/lib.nix".into(), "N", None)
                .unwrap_err()
                .to_string()
        };
        assert!(err("nope").contains("No stage \"nope\""), "{}", err("nope"));
        // Its context isn't given
        assert!(err("out-3333333333333333").contains("cwd-3333333333333333"));
    }

    #[test]
    fn git_checkouts_are_fetched_at_their_commit() {
        let flags = ["--keep-git-dir=false".to_owned()];
        let src = "https://github.com/dtolnay/itoa.git#e2766b868e4ac1ae2bf5bea1ac43d4c0da23b899";
        assert_eq!(
            add(&flags, src).unwrap(),
            r#"builtins.fetchGit { url = "https://github.com/dtolnay/itoa.git"; rev = "e2766b868e4ac1ae2bf5bea1ac43d4c0da23b899"; allRefs = true; submodules = true; }"#
        );
        assert!(add(&[], src).is_err());
    }

    #[test]
    fn nix_strings() {
        assert_eq!(nix_str("a\"b\\c${d}$e\n"), r#""a\"b\\c\${d}$e\n""#);
    }
}
