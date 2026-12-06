//! Turns the Containerfiles we write into Nix expressions building the same stages.
//!
//! Only our own dialect: a Rust base `FROM` an image (its toolchain is all that's taken from it),
//! `ADD`s of crates and git checkouts, RUN stages `FROM` a base (`WORKDIR`s then one `RUN`, with
//! `--mount`s and a heredoc), and `COPY --parents` stages picking what a RUN wrote.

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

/// Stages by name. Unnamed ones (e.g. a final path's last) aren't kept.
fn parse(containerfile: &str) -> Result<HashMap<String, ParsedStage>> {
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
            continue; // Global ARGs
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
    Ok(stages)
}

fn parse_mount(mount: &str) -> Result<Mount> {
    let (mut from, mut source, mut dst) = (None, None, None);
    for kv in mount.split(',') {
        match kv.split_once('=') {
            Some(("from", v)) => from = Some(v.to_owned()),
            Some(("source", v)) => source = Some(v.to_owned()),
            Some(("dst", v)) => dst = Some(v.to_owned()),
            _ => bail!("Unsupported mount option {kv:?} in {mount:?}"),
        }
    }
    match (from, dst) {
        (Some(from), Some(dst)) => Ok(Mount { from, source, dst }),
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
    let mut t = Translator {
        stages: parse(containerfile)?,
        contexts,
        bindings: [].into(),
        bases: [].into(),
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
        let node = self.node(from)?;
        Ok(format!("\"${{{node}}}{}\"", source.trim_end_matches('/')))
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
            [Instr::Add { flags, src, dst }] if dst == "/" => add(flags, src)?,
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
        let (Some(from), true) = (from, parents) else {
            bail!("Unsupported COPY in {name:?}: only COPY --parents --from=<stage>")
        };
        let copies: Vec<_> = srcs
            .iter()
            .map(|src| match src.split_once("/./") {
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
        for Mount { from, source, dst } in mounts {
            let src = self.source_of(from, source.as_deref())?;
            ms.push(format!("{{ src = {src}; dst = {}; }}", nix_str(&expand(dst, &env)?)));
        }

        let env = env
            .iter()
            .map(|(k, v)| format!("{} = {};", nix_str(k), nix_str(v)))
            .collect::<Vec<_>>()
            .join(" ");
        Ok(format!(
            "g.run {{\n    name = {name};\n    rust = {toolchain};\n    env = {{ {env} }};\n    workdirs = [ {workdirs} ];\n    mounts = [\n      {mounts}\n    ];\n    script = {script};\n    copies = [ {copies} ];\n  }}",
            name = nix_str(name),
            workdirs = workdirs.iter().map(|w| nix_str(w)).collect::<Vec<_>>().join(" "),
            mounts = ms.join("\n      "),
            script = nix_str(script),
            copies = copies.join(" "),
        ))
    }

    /// A Rust base: only its ENVs and the toolchain `rustup-init` installs in it are kept
    fn base(&mut self, name: &str) -> Result<&Base> {
        if !self.bases.contains_key(name) {
            let stage = self.stage(name)?;
            if stage.from == "scratch" || self.stages.contains_key(&stage.from) {
                bail!("Unsupported base {name:?}: not FROM an image")
            }
            let mut env: BTreeMap<_, _> = [("PATH".to_owned(), IMAGE_PATH.to_owned())].into();
            let mut rustup = None;
            for instr in &stage.instrs {
                match instr {
                    Instr::Env(kvs) => {
                        for (k, v) in kvs {
                            let v = expand(v, &env)?;
                            let _ = env.insert(k.clone(), v);
                        }
                    }
                    Instr::Run { script, .. } => {
                        if let Some(line) = script.lines().find(|l| l.starts_with("/rustup-init "))
                        {
                            rustup = Some(line.to_owned());
                        }
                    }
                    _ => {}
                }
            }
            let Some(rustup) = rustup else { bail!("No rustup-init call in base {name:?}") };
            let toolchain = toolchain(&rustup)?;
            let id = format!("{}_toolchain", ident(name));
            let _ = self.bindings.insert(id.clone(), toolchain);
            let _ = self.bases.insert(name.to_owned(), Base { toolchain: id, env });
        }
        Ok(&self.bases[name])
    }
}

/// `/rustup-init --verbose -y --no-modify-path --profile minimal --default-toolchain T --default-host H [--target X] [--component a,b]`
fn toolchain(rustup: &str) -> Result<String> {
    let mut words = rustup.split_whitespace();
    let (mut name, mut host, mut targets, mut components) = (None, None, vec![], vec![]);
    while let Some(word) = words.next() {
        let mut val =
            || words.next().ok_or_else(|| anyhow!("Missing value of {word} in {rustup:?}"));
        match word {
            "--default-toolchain" => name = Some(val()?),
            "--default-host" => host = Some(val()?),
            "--target" => targets.extend(val()?.split(',')),
            "--component" => components.extend(val()?.split(',')),
            "--profile" if val()? != "minimal" => bail!("Unsupported rustup profile in {rustup:?}"),
            _ => {}
        }
    }
    let (Some(name), Some(host)) = (name, host) else { bail!("Unsupported {rustup:?}") };
    let Some(channel) = name.strip_suffix(&format!("-{host}")) else {
        bail!("Unsupported toolchain {name:?}: not for {host}")
    };
    let list = |xs: &[&str]| xs.iter().map(|x| nix_str(x)).collect::<Vec<_>>().join(" ");
    Ok(format!(
        "g.toolchain {{ name = {}; channel = {}; host = {}; targets = [ {} ]; components = [ {} ]; }}",
        nix_str(name),
        nix_str(channel),
        nix_str(host),
        list(&targets),
        list(&components),
    ))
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
FROM scratch AS rustup-1.94.0-x86_64-unknown-linux-gnu
ADD --chmod=u+x --checksum=sha256:4acc \
  https://static.rust-lang.org/rustup/archive/1.29.0/x86_64-unknown-linux-gnu/rustup-init /rustup-init
FROM --platform=$BUILDPLATFORM docker.io/library/debian:trixie-slim@sha256:cedb AS rust-0911c90d14888a10
SHELL ["/bin/sh", "-eux", "-c"]
RUN <<'EOR'
apt-get update && DEBIAN_FRONTEND=noninteractive apt-get satisfy --no-install-recommends -y ca-certificates gcc libc6-dev
EOR
ENV       CARGO_HOME=/usr/local/cargo \
         RUSTUP_HOME=/usr/local/rustup \
    RUSTUP_TOOLCHAIN=1.94.0-x86_64-unknown-linux-gnu
ENV CARGO=$RUSTUP_HOME/toolchains/$RUSTUP_TOOLCHAIN/bin/cargo \
    RUSTC=$RUSTUP_HOME/toolchains/$RUSTUP_TOOLCHAIN/bin/rustc \
     PATH=$CARGO_HOME/bin:$PATH
RUN \
  --mount=from=rustup-1.94.0-x86_64-unknown-linux-gnu,source=/rustup-init,dst=/rustup-init \
  <<'EOR'
/rustup-init --verbose -y --no-modify-path --profile minimal --default-toolchain 1.94.0-x86_64-unknown-linux-gnu --default-host x86_64-unknown-linux-gnu --component clippy
chmod -R a+w $RUSTUP_HOME $CARGO_HOME
EOR
FROM scratch AS cratesio-memchr-2.7.6
ADD --chown=0:0 --unpack --checksum=sha256:f52b \
  https://static.crates.io/crates/memchr/memchr-2.7.6.crate /
FROM rust-0911c90d14888a10 AS dep-n-memchr-2.7.6-71b71c3175d9b595
WORKDIR /target/release/deps
RUN --network=none \
  --mount=from=cratesio-memchr-2.7.6,source=/memchr-2.7.6,dst=$CARGO_HOME/registry/src/index.crates.io-1949cf8c6b5b557f/memchr-2.7.6 \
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
  --mount=from=out-71b71c3175d9b595,dst=/target/release/deps/libmemchr-71b71c3175d9b595.rmeta,source=/deps/libmemchr-71b71c3175d9b595.rmeta \
  --mount=from=cwd-3333333333333333,dst=/home/u/wrk/src,source=/src \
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
      { src = builtins.path { path = "/home/u/wrk/src"; name = "source"; }; dst = "/home/u/wrk/src"; }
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
  s_rust-0911c90d14888a10_toolchain = g.toolchain { name = "1.94.0-x86_64-unknown-linux-gnu"; channel = "1.94.0"; host = "x86_64-unknown-linux-gnu"; targets = [  ]; components = [ "clippy" ]; };
in
s_out-3333333333333333

"#]]
        );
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
