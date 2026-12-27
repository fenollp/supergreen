//! When a Containerfile may be too big for the runner, or it was (or always, with the
//! `unpackedresults` experiment): dependencies with a stored result aren't rebuilt, nor taken from
//! the runner's cache. Each one's output stage is made of its result instead:
//!
//! ```text
//! FROM unpacked AS bundled
//!
//! FROM scratch AS out-d579…
//! COPY --link --parents --from=bundled /<sha256 of its result>/./deps/libitoa-….rlib /
//! ```
//! That stage holds the very files its recipe's would that get mounted (only these get sent), so
//! the `RUN`s mounting from it get the same cache keys as with the whole Containerfile (they are
//! made of the content mounted and of how mounts spread over stages, which this keeps). The runner
//! then starts building at the first crate without a result, and the Containerfile only holds
//! recipes from there on. Results nothing uses (eg. transitive dependencies' rmetas) are left out.
//!
//! The final path (eg. `recipes/`) keeps the whole Containerfile: it stays portable.
//!
//! Results get unpacked as with the `compactfolder` experiment (see [`crate::cache::unpacked`]),
//! which mounts from that one context instead: that keeps no cache key.

use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use anyhow::Result;
use camino::Utf8Path;
use log::{info, warn};

use super::{BuildContext, Compacted, Md, MdId, append_blocks};
use crate::{
    cache::unpacked::{ALIAS, CONTEXT},
    green::Green,
    runner_limits::may_be_too_big,
    stage::Stage,
};

impl Md {
    /// Writes beside `containerfile_path` a Containerfile where dependencies with a stored result
    /// are given as such. `None` when none has a result, or when the whole one isn't `too_big`,
    /// may not be (not judged with `compact*` experiments) and `unpackedresults` is off.
    pub(crate) async fn given_results(
        &self,
        green: &Green,
        mds: &[Rc<Self>],
        containerfile_path: &Utf8Path,
        too_big: bool,
    ) -> Result<Option<Compacted>> {
        // Experiments with other ways get theirs once the runner refused it
        let may_be = !green.compacts() && may_be_too_big(containerfile_path);
        if !too_big && !green.unpackedresults() && !may_be {
            return Ok(None);
        }
        let true = green.runner.is_buildkit() else { return Ok(None) };
        let Some(ref dirs) = green.computed.paths.dirs else { return Ok(None) };
        // Stored results were made without the experiments that keep this run from storing any
        let true = green.keeps_results() else { return Ok(None) };

        let (mut results, mut ids) = (vec![], BTreeMap::new());
        for md in givable(mds) {
            let stage = md.output_stage();
            // Only a result of the recipe it would be built with
            match dirs.layer_of(&dirs.result_of(&stage, md.recipe())) {
                Ok(Some(layer)) => {
                    let _ = ids.insert(stage.clone(), md.this);
                    results.push((stage, layer));
                }
                Ok(None) => info!("no result for {}: keeping its recipe", md.this),
                Err(e) => warn!("keeping the recipe of {}: {e}", md.this),
            }
        }
        let unpacked = dirs.unpack(&results).await;
        let given: BTreeMap<MdId, String> = (results.iter())
            .filter(|(stage, _)| unpacked.contains(stage))
            .map(|(stage, layer)| (ids[stage], dirs.unpacked_dir(layer).to_owned()))
            .collect();
        if given.is_empty() {
            return Ok(None);
        }
        info!("giving {} of {} dependencies as results", given.len(), mds.len());

        let mut containerfile = green.new_containerfile();
        containerfile.push(&self.blocks_given(mds, &given));
        let path = containerfile_path.with_extension("given.Dockerfile");
        containerfile.write_to(&path)?;

        let context = BuildContext { name: Stage::unpacked(), uri: dirs.unpacked.clone() };
        Ok(Some(Compacted { containerfile: path, contexts: [context].into() }))
    }

    /// The blocks of the whole Containerfile, but the recipes of the `given` dependencies: these
    /// are their unpacked results' dirs, by Md. Stages of theirs that other stages use (eg. the
    /// sources a build script runs in) are kept, where they were.
    #[must_use]
    fn blocks_given(&self, mds: &[Rc<Self>], given: &BTreeMap<MdId, String>) -> String {
        // Without `taken`: each given stage holds its whole result
        let compose = |needed: &BTreeSet<String>, taken: Option<&BTreeMap<String, Taken>>| {
            let mut blocks = format!("FROM {CONTEXT} AS {ALIAS}\n\n");
            let mut visited = BTreeSet::new(); // Only ever asked what it holds, never iterated
            for md in mds {
                if let Some(dir) = given.get(&md.this) {
                    let out = md.output_stage();
                    let kept = md.own_blocks().filter(|(name, _)| needed.contains(*name));
                    append_blocks(&mut blocks, &mut visited, kept);
                    let copy = match taken.map(|taken| taken.get(&out.to_string())) {
                        None | Some(Some(Taken::Whole)) => format!("--from={ALIAS} /{dir}/"),
                        Some(Some(Taken::Paths(paths))) => {
                            let srcs: Vec<_> =
                                paths.iter().map(|p| format!("/{dir}/.{p}")).collect();
                            format!("--parents --from={ALIAS} {}", srcs.join(" "))
                        }
                        Some(None) => continue, // Used by none
                    };
                    blocks.push_str(&format!("FROM scratch AS {out}\nCOPY --link {copy} /\n\n"));
                } else {
                    append_blocks(&mut blocks, &mut visited, md.own_blocks());
                    blocks.push('\n');
                }
            }
            append_blocks(&mut blocks, &mut visited, self.own_blocks());
            blocks
        };

        let givens: BTreeSet<_> = (mds.iter())
            .filter(|md| given.contains_key(&md.this))
            .flat_map(|md| md.own_blocks().map(|(name, _)| name.to_owned()).collect::<Vec<_>>())
            .collect();
        let mut needed = BTreeSet::new();
        loop {
            let blocks = compose(&needed, None);
            // Also those defined too late: kept stages build on others (eg. the Rust base)
            let missing: Vec<_> =
                used_undefined(&blocks).into_iter().filter(|name| givens.contains(name)).collect();
            let before = needed.len();
            needed.extend(missing);
            if needed.len() == before {
                // All that's missing is either images or already there: given stages only use the
                // build context, so what they hold changes nothing else.
                return compose(&needed, Some(&taken_from(&blocks)));
            }
        }
    }
}

/// What gets used of a stage
#[derive(Debug, PartialEq, Eq)]
enum Taken {
    Whole,
    /// Absolute paths, within the stage
    Paths(BTreeSet<String>),
}

/// Dependencies whose results may be given: none of local code of unknown contents, nor any built
/// on some (see [`Md::reusable`]). Such results are only ever as their crate's code first was:
/// their names stay the same across its edits, and the first result of a name stays.
fn givable(mds: &[Rc<Md>]) -> impl Iterator<Item = &Rc<Md>> {
    let local: BTreeSet<_> =
        mds.iter().filter(|md| md.of_unknown_local_code()).map(|md| md.this).collect();
    mds.iter().filter(move |md| !local.contains(&md.this) && !md.deps().any(|d| local.contains(&d)))
}

/// What gets used of the stages these blocks use: `--mount=from=<stage>,src=<path>` takes
/// a path, anything else (eg. `COPY --from=` or a mount without `src=`) the whole stage.
#[must_use]
fn taken_from(blocks: &str) -> BTreeMap<String, Taken> {
    let mut taken: BTreeMap<String, Taken> = BTreeMap::new();
    for word in blocks.split_whitespace() {
        let (from, path) = if let Some(flags) = word.strip_prefix("--mount=") {
            let kvs = || flags.split(',');
            let Some(from) = kvs().find_map(|kv| kv.strip_prefix("from=")) else { continue };
            let path = kvs().find_map(|kv| kv.strip_prefix("src="));
            // Anything but a plain absolute path: let it all be there
            let plain =
                |p: &&str| p.starts_with('/') && p.split('/').all(|c| !matches!(c, "." | ".."));
            (from, path.filter(plain))
        } else if let Some(from) = word.strip_prefix("--from=") {
            (from, None)
        } else {
            continue;
        };
        let entry = taken.entry(from.to_owned()).or_insert_with(|| Taken::Paths(BTreeSet::new()));
        match (path, &mut *entry) {
            (Some(path), Taken::Paths(paths)) => {
                let _ = paths.insert(path.to_owned());
            }
            (None, _) => *entry = Taken::Whole,
            (Some(_), Taken::Whole) => {}
        }
    }
    taken
}

/// What these blocks use that isn't defined above where it's used: images, and stages missing or
/// defined too late (BuildKit then takes them for images).
#[must_use]
fn used_undefined(blocks: &str) -> BTreeSet<String> {
    let (mut defined, mut used) = (BTreeSet::new(), BTreeSet::new());
    let mut uses = |from: &str, defined: &BTreeSet<String>| {
        if !defined.contains(from) {
            let _ = used.insert(from.to_owned());
        }
    };
    for line in blocks.lines() {
        let words: Vec<_> = line.split_whitespace().collect();
        let mut named = None;
        if let ["FROM", rest @ ..] = words.as_slice() {
            // FROM [--platform=..] <stage or image> [AS <name>]
            let mut rest = rest.iter().skip_while(|word| word.starts_with("--"));
            if let Some(from) = rest.next() {
                uses(from, &defined);
            }
            if let (Some(&"AS"), Some(name)) = (rest.next(), rest.next()) {
                named = Some((*name).to_owned());
            }
        }
        for word in words {
            let flags = word.strip_prefix("--mount=").unwrap_or(word);
            if let Some(from) = flags
                .split(',')
                .find_map(|kv| kv.strip_prefix("from="))
                .or_else(|| word.strip_prefix("--from="))
            {
                uses(from, &defined);
            }
        }
        defined.extend(named);
    }
    used
}

#[test]
fn given_dependencies_are_their_results_others_keep_their_recipe() {
    let md_of = |id: u64| {
        let mdid = MdId::from(id);
        let mut md: Md = mdid.into();
        let dep = Stage::new(&format!("dep-{mdid}"));
        md.push_block(&dep, &format!("FROM rust AS {dep}\nRUN rustc"));
        let out = Stage::output(mdid);
        md.push_block(&out, &format!("FROM scratch AS {out}\nCOPY --link --from={dep} /t /"));
        md
    };
    let (given, unused, kept) =
        (md_of(0x1111111111111111), md_of(0x4444444444444444), md_of(0x2222222222222222));
    let mut this: Md = MdId::from(0x3333333333333333).into();
    let run = Stage::new("dep-3333333333333333");
    this.push_block(
        &run,
        &format!(
            "FROM rust AS {run}\nRUN \\\n  --mount=from=out-1111111111111111,dst=/d/a,src=/deps/a \\\n  --mount=from=out-2222222222222222,dst=/d/b,src=/deps/b \\\n  --mount=from=out-1111111111111111,src=/out,dst=/o \\\n  rustc"
        ),
    );
    let blocks = this.blocks_given(
        &[Rc::new(given.clone()), Rc::new(unused.clone()), Rc::new(kept)],
        &[(given.this(), "e5e8".to_owned()), (unused.this(), "f00d".to_owned())].into(),
    );
    assert_eq!(
        blocks,
        "\
FROM unpacked AS bundled

FROM scratch AS out-1111111111111111
COPY --link --parents --from=bundled /e5e8/./deps/a /e5e8/./out /

FROM rust AS dep-2222222222222222
RUN rustc
FROM scratch AS out-2222222222222222
COPY --link --from=dep-2222222222222222 /t /

FROM rust AS dep-3333333333333333
RUN \\
  --mount=from=out-1111111111111111,dst=/d/a,src=/deps/a \\
  --mount=from=out-2222222222222222,dst=/d/b,src=/deps/b \\
  --mount=from=out-1111111111111111,src=/out,dst=/o \\
  rustc
"
    );
}

#[test]
fn stages_of_given_dependencies_that_others_use_are_kept() {
    let (src, run) = (Stage::new("cratesio-libc-0.2.177"), Stage::new("run-x"));
    let compiled = {
        let mdid = MdId::from(0x1111111111111111);
        let mut md: Md = mdid.into();
        md.push_block(&src, &format!("FROM scratch AS {src}\nADD libc.crate /"));
        let dep = Stage::new(&format!("dep-{mdid}"));
        md.push_block(&dep, &format!("FROM rust AS {dep}\nRUN --mount=from={src} rustc"));
        let out = Stage::output(mdid);
        md.push_block(&out, &format!("FROM scratch AS {out}\nCOPY --link --from={dep} /t /"));
        md
    };
    let mut ran: Md = MdId::from(0x2222222222222222).into();
    ran.push_block(&run, &format!("FROM rust AS {run}\nRUN --mount=from={src},dst=/s ./build"));

    let blocks = ran
        .blocks_given(&[Rc::new(compiled.clone())], &[(compiled.this(), "e5e8".to_owned())].into());
    assert_eq!(
        blocks,
        "\
FROM unpacked AS bundled

FROM scratch AS cratesio-libc-0.2.177
ADD libc.crate /
FROM rust AS run-x
RUN --mount=from=cratesio-libc-0.2.177,dst=/s ./build
"
    );
}

#[test]
fn results_of_local_code_and_of_what_builds_on_it_are_not_given() {
    let md = |mdid: u64, code: Stage, deps: &[u64]| {
        let mut md: Md = MdId::from(mdid).into();
        md.push_block(&code, "FROM scratch AS code");
        md.deps = deps.iter().copied().map(MdId::from).collect();
        Rc::new(md)
    };
    let cratesio = |name: &str| Stage::cratesio(name).unwrap();
    let mds = [
        md(1, cratesio("a-1.0.0"), &[]),
        md(2, Stage::local(MdId::from(2)), &[1]),
        md(3, cratesio("c-1.0.0"), &[1, 2]), // eg. [patch]ed to depend on 2
        md(4, cratesio("d-1.0.0"), &[1]),
    ];
    let given: Vec<_> = givable(&mds).map(|md| md.this).collect();
    assert_eq!(given, [MdId::from(1), MdId::from(4)]);
}

#[test]
fn what_is_taken_of_stages() {
    let taken = taken_from(
        "\
FROM rust AS x
RUN --mount=from=a,dst=/1,src=/deps/1 \\
  --mount=from=a,src=/deps/2,dst=/2 \\
  --mount=from=b,dst=/b \\
  --mount=from=c,src=/deps/../etc,dst=/c \\
  --mount=from=d,src=/x,dst=/d \\
  --mount=type=cache,dst=/cache true
COPY --link --from=d /y /
",
    );
    let paths = |ps: &[&str]| Taken::Paths(ps.iter().map(|p| (*p).to_owned()).collect());
    assert_eq!(
        taken,
        [
            ("a".to_owned(), paths(&["/deps/1", "/deps/2"])),
            ("b".to_owned(), Taken::Whole),
            ("c".to_owned(), Taken::Whole),
            ("d".to_owned(), Taken::Whole),
        ]
        .into()
    );
}

#[test]
fn stages_are_told_from_images() {
    let used = used_undefined(
        "\
FROM --platform=$BUILDPLATFORM docker.io/library/rust:1 AS rust-base
FROM rust-base AS dep-x
RUN --mount=from=src-x,dst=/s \\
  --mount=type=cache,dst=/c true
FROM scratch AS out-x
COPY --link --from=dep-x /t /
FROM late AS dep-y
FROM scratch AS late
",
    );
    assert_eq!(
        used,
        ["docker.io/library/rust:1", "late", "scratch", "src-x"].map(str::to_owned).into()
    );
}

/// A kept stage comes after the stages it builds on, even when others' recipes use these later.
/// (corpus: RapidRAW's crate mounted its build script run's stage, as it writes into its sources:
/// that run came before the Rust base it builds on, then taken for an image)
#[test]
fn kept_stages_of_given_dependencies_come_after_their_own() {
    let (base, run) = (Stage::new("rust-base"), Stage::new("run-x"));
    let ran = {
        let mut md: Md = MdId::from(0x1111111111111111).into();
        md.push_block(&base, &format!("FROM docker.io/library/rust:1 AS {base}"));
        md.push_block(&run, &format!("FROM {base} AS {run}\nRUN ./build"));
        let out = Stage::output(md.this());
        md.push_block(&out, &format!("FROM scratch AS {out}\nCOPY --link --from={run} /o /"));
        md
    };
    let other = {
        let mut md: Md = MdId::from(0x2222222222222222).into();
        md.push_block(&base, &format!("FROM docker.io/library/rust:1 AS {base}"));
        let dep = Stage::new("dep-y");
        md.push_block(&dep, &format!("FROM {base} AS {dep}\nRUN rustc"));
        md
    };
    let mut md: Md = MdId::from(0x3333333333333333).into();
    let dep = Stage::new("dep-z");
    md.push_block(&dep, &format!("FROM {base} AS {dep}\nRUN --mount=from={run},dst=/s rustc"));

    let blocks = md.blocks_given(
        &[Rc::new(ran.clone()), Rc::new(other)],
        &[(ran.this(), "e5e8".to_owned())].into(),
    );
    let at = |name: &str| blocks.find(&format!(" AS {name}\n")).unwrap();
    assert!(at("rust-base") < at("run-x"), "{blocks}");
    assert_eq!(
        used_undefined(&blocks),
        ["docker.io/library/rust:1", "unpacked"].map(str::to_owned).into(),
        "{blocks}"
    );
}

#[tokio::test]
async fn results_are_given_once_too_big() {
    use crate::{
        cache::{compressing::head::Head, oci::Layer},
        dirs::Dirs,
        runner::Runner,
        sys::{Sys, TAR_MODE, fake::FakeFs, fs},
    };

    let _guard = Sys::install(Sys { fs: FakeFs::new(), ..Sys::fake() });
    let dirs = Dirs::faked();
    let mut dep = Md::from(MdId::from(0x1111111111111111));
    dep.push_block(&dep.output_stage(), "FROM scratch AS out-1111111111111111");

    // An empty tarball, stored as results are: compressed, headed, with its layout
    let tar = [0u8; 1024];
    let mut zst = Head::of(&tar).frame();
    zst.extend(ruzstd::encoding::compress_to_vec(
        tar.as_slice(),
        ruzstd::encoding::CompressionLevel::Fastest,
    ));
    let result = dirs.result_of(&dep.output_stage(), dep.recipe());
    fs().create_dir_all(result.parent().unwrap()).unwrap();
    fs().write_atomic_bytes(&result, &zst, TAR_MODE).unwrap();
    dirs.write_layout(&Layer::of_stored(result, zst.as_slice()).unwrap()).unwrap();

    let mut md = Md::from(MdId::from(0x2222222222222222));
    md.push_block(
        &md.output_stage(),
        "FROM scratch AS out-2222222222222222\nRUN --mount=from=out-1111111111111111,src=/x,dst=/x true",
    );
    let mds = [Rc::new(dep)];
    let mut green = Green { runner: Runner::Docker, ..Default::default() };
    green.computed.paths.dirs = Some(dirs);
    let path = Utf8Path::new("/target/b.Dockerfile");
    fs().create_dir_all("/target".into()).unwrap();

    // Small enough
    assert!(md.given_results(&green, &mds, path, false).await.unwrap().is_none());

    // The runner said otherwise
    let given = md.given_results(&green, &mds, path, true).await.unwrap().unwrap();
    assert_eq!(given.contexts.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["unpacked"]);
    let containerfile = fs().read_to_string(&given.containerfile).unwrap();
    assert!(
        containerfile.contains(
            "FROM scratch AS out-1111111111111111\nCOPY --link --parents --from=bundled /"
        ),
        "{containerfile}"
    );
    assert!(containerfile.contains("/./x /\n"), "{containerfile}");
}
