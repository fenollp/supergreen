use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

use anyhow::{Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use indexmap::IndexSet;
use log::info;
use serde::{Deserialize, Serialize};

use crate::{
    all_our_envs::CARGOGREEN_FINAL_PATH,
    green::Green,
    md::{BuildContext, DIESES, Md, MdId, Mds},
    sys::fs,
};

#[derive(Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub(crate) struct Final {
    #[doc = envdocs!(CARGOGREEN_FINAL_PATH)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "final-path")]
    pub(crate) path: Option<Utf8PathBuf>,
}

impl Final {
    pub(crate) fn path_from_env(path: &str, var: &str) -> Result<Utf8PathBuf> {
        if path.is_empty() {
            bail!("{var} is empty")
        }
        if path == "-" {
            bail!("{var} must not be {path:?}")
        }
        let path =
            camino::absolute_utf8(path).map_err(|e| anyhow!("Failed canonicalizing {var}: {e}"))?;
        if let Some(dir) = path.parent()
            && !fs().is_dir(dir)
        {
            bail!("{var}={path} is not in an existing directory")
        }
        let probed = if fs().exists(&path) {
            fs().append(&path, "")
        } else {
            fs().write(&path, "").and_then(|()| fs().remove_file(&path))
        };
        if let Err(e) = probed {
            bail!("{var}={path} is not writable: {e}")
        }
        Ok(path)
    }
}

#[must_use]
fn strip_comments(doc: &str) -> String {
    let mut buf = String::new();
    for line in doc.lines() {
        if !line.starts_with(DIESES) {
            buf.push_str(line);
            buf.push('\n');
        }
    }
    buf
}

#[must_use]
fn render_reproducer(contexts: &BTreeSet<BuildContext>, call: &str, envs: &str) -> String {
    let mut buf = String::new();
    buf.push('\n');
    buf.push_str("# Pipe this file to");
    if !contexts.is_empty() {
        //TODO: or additional-build-arguments
        buf.push_str(" (not portable due to usage of local build contexts)");
    }
    buf.push_str(&format!(":\n# {envs} \\\n"));
    buf.push_str(&format!("#   {call} <THIS_FILE\n"));
    buf
}

/// Ends a final path whose Containerfile the builder rejects: see [`crate::md::Compacted`].
const TOO_BIG: &str = "# Not portable: too big for the builder (BuildKit's 16 MiB limits) as is. \
Only buildable compacted, along with results cached on the host that wrote this.";

/// Comments `mds` out, then the final stage: one that holds what every leaf built. Then says
/// when the recipe is `too_big` to build as is.
#[must_use]
fn render_trailing_stage(mds: &[String], installs: &[&Install], too_big: bool) -> String {
    let mut buf = String::new();
    for md in mds {
        buf.push('\n');
        for line in md.lines() {
            Md::comment_pretty(line, &mut buf);
        }
    }
    buf.push_str("\nFROM scratch\n");
    for Install { from, src, dst } in installs {
        buf.push_str(&format!("COPY --link --from={from} {src} /{dst}\n"));
    }
    if too_big {
        buf.push('\n');
        buf.push_str(TOO_BIG);
        buf.push('\n');
    }
    buf
}

/// One call that builds every leaf: their flags, each once, stdin (`-`) last.
#[must_use]
fn merge_calls<'a>(calls: impl Iterator<Item = &'a str>) -> String {
    let mut flags: IndexSet<&str> = calls.flat_map(str::split_whitespace).collect();
    if flags.shift_remove("-") {
        flags.insert("-");
    }
    flags.into_iter().collect::<Vec<_>>().join(" ")
}

/// A run of digits (as a number) or of anything else (case aside)
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Chunk {
    /// How many digits, leading zeros aside, then these digits: compares as numbers do
    Number(usize, String),
    Text(String),
}

/// Natural order, case aside: `bin2` before `bin10`, `Foo` next to `foo`. Then as is: for
/// `Foo` and `foo` to come out in the same order each time.
#[must_use]
fn sort_key(name: &str) -> (Vec<Chunk>, &str) {
    let mut chunks = vec![];
    let mut rest = name;
    while let Some(first) = rest.chars().next() {
        let digits = first.is_ascii_digit();
        let end = rest.find(|c: char| c.is_ascii_digit() != digits).unwrap_or(rest.len());
        let (chunk, tail) = rest.split_at(end);
        chunks.push(if digits {
            let number = chunk.trim_start_matches('0');
            Chunk::Number(number.len(), number.to_owned())
        } else {
            Chunk::Text(chunk.to_lowercase())
        });
        rest = tail;
    }
    (chunks, name)
}

/// What the final stage gets of a crate's build: a file (eg. a binary) out of a stage,
/// installed as `dst`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Install {
    pub(crate) from: String,
    pub(crate) src: String,
    pub(crate) dst: String,
}

/// What a `rustc` call that writes to the final path tells the plugin, for it to write the final
/// path once `cargo` is done (see [`Green::write_final_path`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub(crate) struct Part {
    md: Md,
    /// Where that Md is: its dependencies' are there too, or around (see [`crate::md::Mds`])
    md_path: Utf8PathBuf,
    /// The build call, with the host's workspace root hidden behind `$PWD`
    call: String,
    envs: String,
    installs: Vec<Install>,
    /// Whether its Containerfile was too big for the builder, as is
    too_big: bool,
}

#[cfg(test)]
thread_local! {
    /// Stands in for the plugin, in tests that set it: what wrappers on this thread told it.
    pub(crate) static TOLD: std::cell::RefCell<Option<Vec<Part>>> = const { std::cell::RefCell::new(None) };
}

/// What the plugin got told of the final path: its parts, and the Mds it read for wrappers.
#[derive(Debug, Default)]
pub(crate) struct Finals {
    pub(crate) parts: Vec<Part>,
    /// Most if not all of the parts' dependencies: the rest get read off disk
    pub(crate) known: HashMap<MdId, Arc<Md>>,
}

impl Green {
    #[must_use]
    pub(crate) fn is_primary(&self) -> bool {
        self.env(CARGO_PRIMARY_PACKAGE!()).map(|x| x == "1").unwrap_or_default()
    }

    #[must_use]
    fn should_write_final_path(&self) -> bool {
        self.r#final.path.is_some() && (self.finalpathnonprimary() || self.is_primary())
    }

    /// Tells the plugin what this crate brings to the final path, for it to write it once `cargo`
    /// is done: then every binary (eg.) is in, whichever got built last.
    pub(crate) fn tell_final_part(
        &self,
        md: &Md,
        md_path: &Utf8Path,
        call: &str,
        envs: &str,
        installs: Vec<Install>,
        too_big: bool,
    ) {
        if !self.should_write_final_path() {
            return;
        }
        let part = self.final_part(md, md_path, call, envs, installs, too_big);

        #[cfg(test)]
        let Some(part) = TOLD.with_borrow_mut(|told| match told {
            Some(told) => {
                told.push(part);
                None
            }
            None => Some(part),
        }) else {
            return;
        };

        match self.paths.chitchat() {
            Some(chitchat) => chitchat.final_part(part),
            // The plugin has no socket: it said so, once
            None if self.paths.chitchat_sock.is_none() => {}
            None => self.warn(&format!(
                "{CARGOGREEN_FINAL_PATH} will lack what {} builds: could not tell cargo green",
                md.this(),
            )),
        }
    }

    #[must_use]
    fn final_part(
        &self,
        md: &Md,
        md_path: &Utf8Path,
        call: &str,
        envs: &str,
        installs: Vec<Install>,
        too_big: bool,
    ) -> Part {
        let call = call.replace(self.paths.wroot.as_str(), "$PWD");
        let (md, md_path, envs) = (md.clone(), md_path.to_owned(), envs.to_owned());
        Part { md, md_path, call, envs, installs, too_big }
    }

    /// Writes the final path out of the parts wrappers told: what builds every crate no other
    /// one depends on (eg. each binary of a package, not its library), then a final stage
    /// holding what they built. Leaves an existing final path as is when no crate got built.
    ///
    /// Leaves come in the natural order of their installs' names, case aside: whichever got
    /// built last, a recipe comes out the same. Each leaf's dependencies are already sorted
    /// (see [`Md::sort_deps`]): the stages of all are those of each in turn, each stage once.
    pub(crate) fn write_final_path(&self, finals: Finals) -> Result<()> {
        let Some(path) = self.r#final.path.as_deref() else { return Ok(()) };
        let Finals { parts, known } = finals;
        if parts.is_empty() {
            return Ok(());
        }

        let depended_on: BTreeSet<_> = parts.iter().flat_map(|part| part.md.deps()).collect();
        let mut leaves: Vec<_> =
            parts.iter().filter(|part| !depended_on.contains(&part.md.this())).collect();
        leaves.sort_by_cached_key(|part| {
            let first = part.installs.iter().map(|Install { dst, .. }| sort_key(dst)).min();
            (first.map(|(chunks, dst)| (chunks, dst.to_owned())), part.md.this())
        });

        let mut caches: HashMap<&Utf8Path, Mds> = HashMap::new(); // Leaves share most deps
        let mut deps = Vec::with_capacity(leaves.len());
        for part in &leaves {
            let mut mds = Vec::with_capacity(part.md.deps().count());
            for mdid in part.md.deps() {
                let md = match known.get(&mdid) {
                    Some(md) => md.clone(),
                    None => {
                        let dir = part.md_path.parent().expect("PROOF: an Md is in a directory");
                        let cache =
                            caches.entry(dir).or_insert_with(|| self.paths.new_mds_cache(dir));
                        Arc::new(Md::clone(&*cache.load(mdid)?))
                    }
                };
                mds.push(md);
            }
            deps.push(mds);
        }

        let leaves_deps = leaves.iter().zip(&deps).map(|(part, mds)| (&part.md, mds.as_slice()));
        let containerfile = Md::containerfile_of(self, leaves_deps, &BTreeSet::new());
        let recipe = self.recipe(containerfile.as_str(), &leaves)?;
        info!("writing (Watomic) final path {path}");
        fs().write_atomic(path, &recipe).map_err(|e| anyhow!("Failed writing {path}: {e}"))
    }

    /// The final path's contents: `containerfile` (which builds `leaves`), how to build it, then
    /// a final stage with what they install, in the natural order of their names.
    fn recipe(&self, containerfile: &str, leaves: &[&Part]) -> Result<String> {
        let mut recipe = if self.finalpathcomments() {
            containerfile.to_owned()
        } else {
            strip_comments(containerfile)
        };

        let contexts: BTreeSet<_> =
            leaves.iter().flat_map(|part| part.md.contexts.iter().cloned()).collect();
        let call = merge_calls(leaves.iter().map(|part| part.call.as_str()));
        let envs = leaves.first().map(|part| part.envs.as_str()).unwrap_or_default(); // Same runner, same envs
        recipe.push_str(&render_reproducer(&contexts, &call, envs));

        let mds = if self.finalpathcomments() {
            leaves.iter().map(|part| part.md.to_string_pretty()).collect::<Result<_>>()?
        } else {
            vec![]
        };
        let mut installs: Vec<_> = leaves.iter().flat_map(|part| &part.installs).collect();
        installs.sort_by(|a, b| {
            sort_key(&a.dst).cmp(&sort_key(&b.dst)).then_with(|| a.from.cmp(&b.from))
        });
        let too_big = leaves.iter().any(|part| part.too_big);
        recipe.push_str(&render_trailing_stage(&mds, &installs, too_big));
        Ok(recipe)
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, rc::Rc, sync::Arc};

    use snapbox::assert_data_eq;

    use super::{Final, Finals, Green, Install, Part, sort_key};
    use crate::{
        dirs::Paths,
        md::{BuildContext, Md, MdId},
        stage::{Stage, bona_fide_bases::X86_64},
        sys::{Fs, Sys, fake::FakeFs},
    };

    macro_rules! WROOT {
        ($path:literal) => {
            concat!("/home/u/wrk", $path)
        };
    }

    const DEBUG: &str = WROOT!("/target/debug");
    const FINAL: &str = WROOT!("/recipe.Dockerfile");

    fn green(experiments: &[&str]) -> Green {
        Green {
            r#final: Final { path: Some(FINAL.into()) },
            experiment: ["finalpathnonprimary"]
                .into_iter()
                .chain(experiments.iter().copied())
                .map(ToOwned::to_owned)
                .collect(),
            paths: Paths {
                wroot: WROOT!("").into(),
                host_target_dir: Some(WROOT!("/target").into()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn with(green: Green, f: impl AsyncFnOnce(Green, Arc<FakeFs>) -> ()) {
        let fs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(f(green, fs));
    }

    /// Builds crate `name` (of Md `this`, depending on `deps`), as a `rustc` call does:
    /// writes its Md, then gives what it would tell the plugin.
    fn build(green: &Green, name: &str, this: u64, deps: &[Rc<Md>], call: &str) -> (Rc<Md>, Part) {
        let mut md: Md = MdId::from(this).into();
        md.push_block(&Stage::new(X86_64), &format!("FROM rust AS {X86_64}"));
        md.push_block(
            &Stage::new(&format!("dep-n-{name}")),
            &format!("FROM {X86_64} AS dep-n-{name}\nRUN rustc --crate-name {name}"),
        );
        let _ = md.sort_deps(deps.to_vec()).unwrap();
        if name == "local" {
            md.contexts.insert(BuildContext { name: Stage::new("cwd"), uri: WROOT!("").into() });
        }
        let md_path = md.this().path(DEBUG.into());
        md.write_to(&green.paths, &md_path).unwrap();

        let installs = vec![Install {
            from: format!("out-{this:016x}"),
            src: format!("/deps/{name}"),
            dst: name.to_owned(),
        }];
        let too_big = name == "big";
        let part = green.final_part(&md, &md_path, call, "FOO=1", installs, too_big);
        (Rc::new(md), part)
    }

    /// Mds all read off disk
    fn finals(parts: Vec<Part>) -> Finals {
        Finals { parts, known: HashMap::new() }
    }

    #[test]
    fn names_sort_naturally_case_aside() {
        let mut names = ["bin10", "Bin2", "bin2", "bin1", "a", "B", "bin02x", "bin2x", "b"];
        names.sort_by(|a, b| sort_key(a).cmp(&sort_key(b)));
        assert_eq!(names, ["a", "B", "b", "bin1", "Bin2", "bin2", "bin02x", "bin2x", "bin10"]);
    }

    /// Checked early: its dir must exist, nothing left behind, an existing one untouched.
    #[test]
    fn a_final_path_is_checked_writable() {
        let fs = FakeFs::new();
        fs.file("/old/recipe.Dockerfile", "FROM old\n");
        fs.readonly("/ro");
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });

        fs.mkdir("/new");
        let path = Final::path_from_env("/new/recipe.Dockerfile", "$var").unwrap();
        assert_eq!(path, "/new/recipe.Dockerfile");
        assert_eq!(fs.read(&path), None);

        let err = Final::path_from_env("/nope/recipe.Dockerfile", "$var").unwrap_err().to_string();
        assert!(err.contains("$var=/nope/recipe.Dockerfile is not in an existing directory"));
        assert!(!fs.is_dir("/nope".into()));

        let path = Final::path_from_env("/old/recipe.Dockerfile", "$var").unwrap();
        assert_eq!(fs.read(&path).unwrap(), "FROM old\n");

        let err = Final::path_from_env("/ro/recipe.Dockerfile", "$var").unwrap_err().to_string();
        assert!(err.contains("$var=/ro/recipe.Dockerfile is not writable"));
        for path in ["", "-"] {
            assert!(Final::path_from_env(path, "$var").is_err(), "{path:?}");
        }
    }

    #[test]
    fn without_a_final_path_nothing_is_written() {
        let green = Green { r#final: Final { path: None }, ..green(&[]) };
        with(green, async |green, fs| {
            let (_, part) = build(&green, "crate", 0x0101010101010101, &[], "docker build .");
            green.write_final_path(finals(vec![part])).unwrap();

            assert_eq!(fs.read(FINAL), None);
        });
    }

    /// A no-op build (every crate fresh) keeps the recipe of the one before.
    #[test]
    fn without_parts_the_final_path_is_kept() {
        with(green(&[]), async |green, fs| {
            fs.file(FINAL, "FROM before\n");
            green.write_final_path(Finals::default()).unwrap();

            assert_eq!(fs.read(FINAL).unwrap(), "FROM before\n");
        });
    }

    #[test]
    fn the_md_dump_is_dropped_unless_asked_for() {
        with(green(&[]), async |green, fs| {
            let (_, part) = build(&green, "crate", 0x0101010101010101, &[], "docker build .");
            green.write_final_path(finals(vec![part])).unwrap();

            assert_snapshots_eq!(
                fs.read(FINAL).unwrap(),
                snapbox::str![[r#"
...
ARG SOURCE_DATE_EPOCH=8
ARG RUSTUP_DIST_SERVER=https://static.rust-lang.org
FROM rust AS rust-548bc4362232b1e5

FROM rust-548bc4362232b1e5 AS dep-n-crate
RUN rustc --crate-name crate

# Pipe this file to:
# FOO=1 \
#   docker build . <THIS_FILE

FROM scratch
COPY --link --from=out-0101010101010101 /deps/crate /crate

"#]]
            );
        });
    }

    #[test]
    fn finalpathcomments_keeps_the_md_dump() {
        with(green(&["finalpathcomments"]), async |green, fs| {
            let (_, part) = build(&green, "crate", 0x0101010101010101, &[], "docker build .");
            green.write_final_path(finals(vec![part])).unwrap();

            assert_snapshots_eq!(
                fs.read(FINAL).unwrap(),
                snapbox::str![[r##"
...
ARG SOURCE_DATE_EPOCH=8
ARG RUSTUP_DIST_SERVER=https://static.rust-lang.org
FROM rust AS rust-548bc4362232b1e5

FROM rust-548bc4362232b1e5 AS dep-n-crate
RUN rustc --crate-name crate

# Pipe this file to:
# FOO=1 \
#   docker build . <THIS_FILE

## stamp = [..]
## this = "0101010101010101"
##
## [[stages]]
##
## [stages.Script]
## stage = "rust-548bc4362232b1e5"
## script = "FROM rust AS rust-548bc4362232b1e5"
##
## [[stages]]
##
## [stages.Script]
## stage = "dep-n-crate"
## script = """
## FROM rust-548bc4362232b1e5 AS dep-n-crate
## RUN rustc --crate-name crate"""

FROM scratch
COPY --link --from=out-0101010101010101 /deps/crate /crate

"##]]
            );
        });
    }

    #[test]
    fn local_build_contexts_make_the_recipe_unportable() {
        with(green(&[]), async |green, fs| {
            let (_, part) = build(&green, "local", 0x0101010101010101, &[], "docker build .");
            green.write_final_path(finals(vec![part])).unwrap();

            assert_data_eq!(
                fs.read(FINAL).unwrap(),
                snapbox::str![[r#"
...
# Pipe this file to (not portable due to usage of local build contexts):
...
"#]]
            );
        });
    }

    #[test]
    fn the_host_workspace_root_is_hidden_behind_pwd() {
        with(green(&[]), async |green, fs| {
            let call = format!("docker build --output=. --build-context=cwd={} -", WROOT!(""));
            let (_, part) = build(&green, "crate", 0x0101010101010101, &[], &call);
            green.write_final_path(finals(vec![part])).unwrap();

            assert_data_eq!(
                fs.read(FINAL).unwrap(),
                snapbox::str![[r#"
...
#   docker build --output=. --build-context=cwd=$PWD - <THIS_FILE
...
"#]]
            );
        });
    }

    /// Every crate no other one depends on ends up in the final stage, whichever got built last:
    /// here the binaries of a package, not its library. Their stages come each once, in the
    /// order of their names (case aside), as do their installs. Their calls make one.
    /// Mds the plugin read for wrappers are not read again.
    #[test]
    fn the_final_stage_holds_every_leaf() {
        let bins = [("zzz", 0x0202020202020202), ("Bbb", 0x0303030303030303), ("aaa", 0x0404)];
        for (nth, bins) in [bins, [bins[2], bins[0], bins[1]]].into_iter().enumerate() {
            with(green(&[]), async |green, fs| {
                let (lib, lib_part) =
                    build(&green, "lib", 0x0101010101010101, &[], "docker build -");
                let mut finals = finals(vec![lib_part]);
                for (name, this) in bins {
                    let call = format!("docker build --tag=img:{name} -");
                    let (_, part) = build(&green, name, this, std::slice::from_ref(&lib), &call);
                    finals.parts.push(part);
                }
                if nth == 1 {
                    fs.remove_file(&lib.this().path(DEBUG.into())).unwrap();
                    let lib = Arc::new(Md::clone(&lib));
                    finals.known = HashMap::from([(lib.this(), lib)]);
                }
                green.write_final_path(finals).unwrap();

                assert_snapshots_eq!(
                    fs.read(FINAL).unwrap(),
                    snapbox::str![[r#"
...
ARG SOURCE_DATE_EPOCH=8
ARG RUSTUP_DIST_SERVER=https://static.rust-lang.org
FROM rust AS rust-548bc4362232b1e5

FROM rust-548bc4362232b1e5 AS dep-n-lib
RUN rustc --crate-name lib

FROM rust-548bc4362232b1e5 AS dep-n-aaa
RUN rustc --crate-name aaa

FROM rust-548bc4362232b1e5 AS dep-n-Bbb
RUN rustc --crate-name Bbb

FROM rust-548bc4362232b1e5 AS dep-n-zzz
RUN rustc --crate-name zzz

# Pipe this file to:
# FOO=1 \
#   docker build --tag=img:aaa --tag=img:Bbb --tag=img:zzz - <THIS_FILE

FROM scratch
COPY --link --from=out-0000000000000404 /deps/aaa /aaa
COPY --link --from=out-0303030303030303 /deps/Bbb /Bbb
COPY --link --from=out-0202020202020202 /deps/zzz /zzz

"#]]
                );
            });
        }
    }

    #[test]
    fn a_too_big_recipe_ends_saying_it_is_not_portable() {
        with(green(&[]), async |green, fs| {
            let (_, part) = build(&green, "crate", 0x0101010101010101, &[], "docker build .");
            green.write_final_path(finals(vec![part])).unwrap();
            assert!(!fs.read(FINAL).unwrap().contains("Not portable"));

            let (_, part) = build(&green, "big", 0x0101010101010101, &[], "docker build .");
            green.write_final_path(finals(vec![part])).unwrap();
            let written = fs.read(FINAL).unwrap();
            let last = written.lines().last().unwrap();
            assert!(last.starts_with("# Not portable: too big for the builder"), "{written}");
        });
    }
}
