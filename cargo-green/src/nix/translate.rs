//! Turns the Containerfiles we write into Nix expressions building the same stages.
//!
//! Only our own dialect: global `ARG`s (expanded in `ADD`s), a Rust base `FROM` an image (only
//! its ENVs and the toolchain it `COPY`s from a stage `ADD`ing it are taken), `ADD`s of crates and
//! git checkouts, RUN stages `FROM` a base (`WORKDIR`s then one `RUN`, with
//! `--mount`s and a heredoc), and `COPY` stages picking what a RUN wrote (with `--parents` or not).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Result, anyhow, bail};
use camino::Utf8Path;
use log::warn;

use crate::md::BuildContext;

/// What `$PATH` is in the images we start from
const IMAGE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Mount {
    from: String,
    source: Option<String>,
    dst: String,
    /// What the RUN writes there is dropped after it
    rw: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Instr {
    Env(Vec<(String, String)>),
    Workdir(String),
    Run { network: bool, mounts: Vec<Mount>, script: String },
    Add { flags: Vec<String>, src: String, dst: String },
    Copy { flags: Vec<String>, srcs: Vec<String>, dst: String },
    Other,
}

#[derive(Debug)]
struct ParsedStage {
    from: String,
    instrs: Vec<Instr>,
}

/// Global `ARG`s' defaults, then stages by name. Unnamed ones (e.g. a final path's last) aren't
/// kept.
fn parse(containerfile: &str) -> Result<(BTreeMap<String, String>, HashMap<String, ParsedStage>)> {
    let mut globals = BTreeMap::new();
    let mut stages = HashMap::new();
    let mut current: Option<(String, ParsedStage)> = None;
    let mut lines = containerfile.lines();
    while let Some(line) = lines.next() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let mut logical = line.to_owned();
        while logical.ends_with('\\') {
            logical.pop();
            let Some(next) = lines.next() else { bail!("Containerfile ends in a continuation") };
            logical.push(' ');
            logical.push_str(next);
        }
        let mut heredoc = None;
        if let Some(head) = logical.strip_suffix("<<'EOR'") {
            let mut body = String::new();
            loop {
                let Some(next) = lines.next() else { bail!("Containerfile ends in a heredoc") };
                if next == "EOR" {
                    break;
                }
                body.push_str(next);
                body.push('\n');
            }
            heredoc = Some(body);
            logical = head.to_owned();
        }

        let mut words = logical.split_whitespace();
        let Some(instr) = words.next() else { continue };
        let words: Vec<&str> = words.collect();
        let flags = || words.iter().filter(|w| w.starts_with("--")).map(|w| (*w).to_owned());
        let args = || words.iter().filter(|w| !w.starts_with("--")).map(|w| (*w).to_owned());

        if instr == "FROM" {
            if let Some((name, stage)) = current.take() {
                stages.insert(name, stage);
            }
            let args: Vec<_> = args().collect();
            match args.as_slice() {
                [from, as_, name] if as_.eq_ignore_ascii_case("AS") => {
                    let stage = ParsedStage { from: from.clone(), instrs: vec![] };
                    current = Some((name.clone(), stage));
                }
                _ => {} // Unnamed: unreachable from our targets
            }
            continue;
        }
        let Some((_, stage)) = current.as_mut() else {
            if instr == "ARG" {
                // Only those with a default: others expand to nothing, which nothing we ADD wants
                for (k, v) in args()
                    .filter_map(|kv| kv.split_once('=').map(|(k, v)| (k.to_owned(), v.to_owned())))
                {
                    let _ = globals.insert(k, v);
                }
            }
            continue;
        };

        let parsed = match instr {
            "ENV" => Instr::Env(
                args()
                    .map(|kv| match kv.split_once('=') {
                        Some((k, v)) => Ok((k.to_owned(), v.to_owned())),
                        None => Err(anyhow!("Unsupported ENV {kv:?}")),
                    })
                    .collect::<Result<_>>()?,
            ),
            "WORKDIR" => Instr::Workdir(args().collect::<Vec<_>>().join(" ")),
            "RUN" => {
                let Some(script) = heredoc.take() else { bail!("Unsupported RUN {logical:?}") };
                let mut network = true;
                let mut mounts = vec![];
                for flag in flags() {
                    if flag == "--network=none" {
                        network = false;
                    } else if let Some(mount) = flag.strip_prefix("--mount=") {
                        mounts.push(parse_mount(mount)?);
                    } else {
                        bail!("Unsupported RUN flag {flag:?}")
                    }
                }
                Instr::Run { network, mounts, script }
            }
            "ADD" | "COPY" => {
                let mut args: Vec<_> = args().collect();
                let Some(dst) = args.pop() else { bail!("Unsupported {instr} {logical:?}") };
                let flags = flags().collect();
                if instr == "ADD" {
                    let [src] = args.as_slice() else { bail!("Unsupported ADD {logical:?}") };
                    Instr::Add { flags, src: src.clone(), dst }
                } else {
                    Instr::Copy { flags, srcs: args, dst }
                }
            }
            _ => Instr::Other,
        };
        stage.instrs.push(parsed);
    }
    if let Some((name, stage)) = current.take() {
        stages.insert(name, stage);
    }
    Ok((globals, stages))
}

fn parse_mount(mount: &str) -> Result<Mount> {
    let (mut from, mut source, mut dst, mut rw) = (None, None, None, false);
    for kv in mount.split(',') {
        match kv.split_once('=') {
            Some(("from", v)) => from = Some(v.to_owned()),
            Some(("src", v)) => source = Some(v.to_owned()),
            Some(("dst", v)) => dst = Some(v.to_owned()),
            None if kv == "rw" => rw = true,
            _ => bail!("Unsupported mount option {kv:?} in {mount:?}"),
        }
    }
    match (from, dst) {
        (Some(from), Some(dst)) => Ok(Mount { from, source, dst, rw }),
        _ => bail!("Unsupported mount {mount:?}"),
    }
}

/// Expands `$VAR` and `${VAR}`, as the Containerfile frontend does
fn expand(txt: &str, env: &BTreeMap<String, String>) -> Result<String> {
    let mut out = String::new();
    let mut rest = txt;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let (name, after) = if let Some(braced) = rest.strip_prefix('{') {
            let Some(end) = braced.find('}') else { bail!("Unterminated ${{ in {txt:?}") };
            (&braced[..end], &braced[end + 1..])
        } else {
            let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
            let end = end.unwrap_or(rest.len());
            (&rest[..end], &rest[end..])
        };
        if name.is_empty() {
            bail!("Unsupported $ in {txt:?}")
        }
        let Some(val) = env.get(name) else { bail!("Unset ${name} in {txt:?}") };
        out.push_str(val);
        rest = after;
    }
    out.push_str(rest);
    Ok(out)
}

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
    toolchain: String,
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
}

/// A Nix expression evaluating to `target`'s files, as the exporter would see them.
pub(super) fn translate(
    containerfile: &str,
    target: &str,
    contexts: &BTreeSet<BuildContext>,
    lib: &Utf8Path,
    nixpkgs: &str,
) -> Result<String> {
    let (args, stages) = parse(containerfile)?;
    let mut t = Translator { args, stages, contexts, bindings: [].into(), bases: [].into() };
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
            [Instr::Add { flags, src, dst }] if dst == "/" => {
                add(flags, &expand(src, &self.args)?)?
            }
            [Instr::Copy { flags, srcs, dst }] if dst == "/" => {
                let flags = flags.clone();
                let srcs = srcs.clone();
                self.copy(name, &flags, &srcs)?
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
        let toolchain = base.toolchain.clone();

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
                Instr::Other => {}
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
            "g.run {{\n    name = {name};\n    rust = {toolchain};\n    env = {{ {env} }};\n    workdirs = [ {workdirs} ];{adds}\n    mounts = [\n      {mounts}\n    ];\n    script = {script};\n    copies = [ {copies} ];\n  }}",
            name = nix_str(name),
            workdirs = workdirs.iter().map(|w| nix_str(w)).collect::<Vec<_>>().join(" "),
            mounts = ms.join("\n      "),
            script = nix_str(script),
            copies = copies.join(" "),
        ))
    }

    /// A Rust base: only its ENVs and the toolchain it `COPY`s from what it `ADD`s are kept
    fn base(&mut self, name: &str) -> Result<&Base> {
        if !self.bases.contains_key(name) {
            let stage = self.stage(name)?;
            if stage.from == "scratch" || self.stages.contains_key(&stage.from) {
                bail!("Unsupported base {name:?}: not FROM an image")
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
            let _ = self.bases.insert(name.to_owned(), Base { toolchain: id, env });
        }
        Ok(&self.bases[name])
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
    use std::collections::BTreeMap;

    use super::{add, expand, nix_str, translate};
    use crate::{md::BuildContext, stage::Stage};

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
        )
        .unwrap();
        assert!(expr.contains(r#"copies = [ { src = "/answers"; } ];"#), "{expr}");
    }

    #[test]
    fn writable_sources() {
        let containerfile = format!(
            "{CONTAINERFILE}\nFROM rust-0911c90d14888a10 AS run-z-memchr-2.7.6-4444444444444444\nWORKDIR /target/release/build/memchr-4444444444444444/out\nCOPY --link --from=cratesio-memchr-2.7.6 /memchr-2.7.6 $CARGO_HOME/registry/src/memchr-2.7.6\nRUN --network=none <<'EOR'\ntouch $CARGO_HOME/registry/src/memchr-2.7.6/written\nEOR\n\nFROM rust-0911c90d14888a10 AS dep-n-memchr-2.7.6-5555555555555555\nWORKDIR /target/release/deps\nRUN --network=none \\\n  --mount=from=run-z-memchr-2.7.6-4444444444444444,src=$CARGO_HOME/registry/src/memchr-2.7.6,dst=$CARGO_HOME/registry/src/memchr-2.7.6,rw \\\n  <<'EOR'\nrustc\nEOR\nFROM scratch AS out-5555555555555555\nCOPY --link --parents --from=dep-n-memchr-2.7.6-5555555555555555 /target/release/./deps /\n"
        );
        let expr =
            translate(&containerfile, "out-5555555555555555", &[].into(), "/lib.nix".into(), "N")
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

    #[test]
    fn unsupported_stages_are_errors() {
        let contexts = [].into();
        let err = |target| {
            translate(CONTAINERFILE, target, &contexts, "/lib.nix".into(), "N")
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
    fn expanding() {
        let env: BTreeMap<_, _> = [("A".to_owned(), "/a".to_owned())].into();
        assert_eq!(expand("$A/b:${A}c", &env).unwrap(), "/a/b:/ac");
        assert!(expand("$B", &env).is_err());
    }

    #[test]
    fn nix_strings() {
        assert_eq!(nix_str("a\"b\\c${d}$e\n"), r#""a\"b\\c\${d}$e\n""#);
    }
}
