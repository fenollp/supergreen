//! The dialect of the Containerfiles we write, as runners other than BuildKit read it.
//!
//! Global `ARG`s, then stages `FROM` an image or another stage, with `ENV`, `WORKDIR`, `SHELL`,
//! `ARG`, heredoc `RUN`s with `--mount=from=..`s (some `rw`), `ADD`s of crates, toolchains and git
//! checkouts, `COPY --parents` picking what a RUN wrote, and `COPY`s of toolchains' parts.

use std::collections::{BTreeMap, HashMap};

use anyhow::{Result, anyhow, bail};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mount {
    pub(crate) from: String,
    pub(crate) source: Option<String>,
    pub(crate) dst: String,
    /// Writable, what's written there being dropped once the RUN is done
    pub(crate) rw: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Instr {
    Env(Vec<(String, String)>),
    Shell(Vec<String>),
    /// A name and its default value
    Arg(String, Option<String>),
    Workdir(String),
    Run {
        network: bool,
        mounts: Vec<Mount>,
        script: String,
    },
    Add {
        flags: Vec<String>,
        src: String,
        dst: String,
    },
    Copy {
        flags: Vec<String>,
        srcs: Vec<String>,
        dst: String,
    },
    Other,
}

#[derive(Debug)]
pub(crate) struct ParsedStage {
    pub(crate) from: String,
    pub(crate) instrs: Vec<Instr>,
}

/// The values global `ARG`s (those before any `FROM`) default to: a stage's `ARG NAME` gets it
#[must_use]
pub(crate) fn global_args(containerfile: &str) -> BTreeMap<String, String> {
    (containerfile.lines())
        .take_while(|line| !line.starts_with("FROM "))
        .filter_map(|line| line.strip_prefix("ARG ")?.trim().split_once('='))
        .map(|(name, default)| (name.to_owned(), default.to_owned()))
        .collect()
}

/// Stages by name. Unnamed ones (e.g. a final path's last) aren't kept.
pub(crate) fn parse(containerfile: &str) -> Result<HashMap<String, ParsedStage>> {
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
            "SHELL" => {
                let json = logical.trim_start()["SHELL".len()..].trim();
                let shell = serde_json::from_str(json)
                    .map_err(|e| anyhow!("Unsupported SHELL {json:?}: {e}"))?;
                Instr::Shell(shell)
            }
            "ARG" => {
                let [arg] = args()
                    .collect::<Vec<_>>()
                    .try_into()
                    .map_err(|_| anyhow!("Unsupported {logical:?}"))?;
                match arg.split_once('=') {
                    Some((name, default)) => Instr::Arg(name.to_owned(), Some(default.to_owned())),
                    None => Instr::Arg(arg, None),
                }
            }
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
pub(crate) fn expand(txt: &str, env: &BTreeMap<String, String>) -> Result<String> {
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{Instr, Mount, expand, global_args, parse};

    #[test]
    fn expanding() {
        let env: BTreeMap<_, _> = [("A".to_owned(), "/a".to_owned())].into();
        assert_eq!(expand("$A/b:${A}c", &env).unwrap(), "/a/b:/ac");
        assert!(expand("$B", &env).is_err());
    }

    #[test]
    fn global_args_are_those_before_any_from() {
        let args = global_args("# syntax=x\nARG A=1\nARG B\nFROM img AS s\nARG C=3\n");
        assert_eq!(args, [("A".to_owned(), "1".to_owned())].into());
    }

    #[test]
    fn mounts() {
        let stages = parse(
            "FROM img AS s\nRUN --network=none \\\n  --mount=from=a,src=/a,dst=/b,rw \\\n  --mount=from=c,dst=/d \\\n  <<'EOR'\ntrue\nEOR\n",
        )
        .unwrap();
        let Instr::Run { mounts, .. } = &stages["s"].instrs[0] else { panic!() };
        assert_eq!(
            mounts,
            &[
                Mount { from: "a".into(), source: Some("/a".into()), dst: "/b".into(), rw: true },
                Mount { from: "c".into(), source: None, dst: "/d".into(), rw: false },
            ]
        );
        assert!(
            parse("FROM img AS s\nRUN --mount=from=a,source=/a,dst=/b <<'EOR'\nEOR\n").is_err()
        );
    }

    #[test]
    fn shells() {
        let stages = parse("FROM img AS s\nSHELL [\"/bin/sh\", \"-eux\", \"-c\"]\n").unwrap();
        assert_eq!(
            stages["s"].instrs,
            [Instr::Shell(vec!["/bin/sh".into(), "-eux".into(), "-c".into()])]
        );
    }
}

#[cfg(test)]
mod expanding_for_all {
    use std::collections::BTreeMap;

    use proptest::prelude::*;

    use super::expand;

    proptest! {
        #[test]
        fn text_without_vars_stays(txt in "[^$]{0,64}") {
            prop_assert_eq!(expand(&txt, &BTreeMap::new()).unwrap(), txt);
        }

        #[test]
        fn vars_get_their_values(
            pre in "[^$]{0,16}",
            name in "[A-Za-z_][A-Za-z0-9_]{0,15}",
            val in "[^$]{0,16}",
            post in "[^$]{0,16}",
        ) {
            let env = [(name.clone(), val.clone())].into();
            prop_assert_eq!(expand(&format!("{pre}${{{name}}}{post}"), &env).unwrap(), format!("{pre}{val}{post}"));
            // Unbraced: the name ends where a char that can't be in one is
            let post = format!("/{post}");
            prop_assert_eq!(expand(&format!("{pre}${name}{post}"), &env).unwrap(), format!("{pre}{val}{post}"));
        }

        #[test]
        fn unset_vars_are_errors(name in "[A-Za-z_][A-Za-z0-9_]{0,15}", post in "/[^$]{0,16}") {
            let err = expand(&format!("${name}{post}"), &BTreeMap::new()).unwrap_err().to_string();
            prop_assert!(err.contains(&format!("Unset ${name}")), "{}", err);
        }
    }
}
