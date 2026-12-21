//! For when a crate's whole Containerfile is too big for the runner: dependencies with a stored
//! result aren't rebuilt, their results are handed over instead. In these ways, as experiments say:
//! * `compactcontexts`: as an image each, standing for their output stage ([`crate::cache::oci`])
//! * `compactimages`: grouped in images of many layers ([`crate::cache::chunks`]), for results
//!   whose mounted files have names of their own; the others as an image each
//! * `compactfolder`: unpacked, all in one local build context ([`crate::cache::unpacked`]). With
//!   `compactimages`: those that weren't grouped.
//!
//! BuildKit's cache key of a `RUN` depends on what it mounts *and* on how these mounts spread over
//! distinct sources. Only an image (or context) per result spreads them as a whole Containerfile
//! does. So with the shared ways:
//! * a dependency whose recipe is kept (its result wasn't stored yet) may well run again
//! * compacted crates get keys that depend on which images this host already had

use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use anyhow::Result;
use camino::{Utf8Path, Utf8PathBuf};
use log::{info, warn};

use super::{BuildContext, Md};
use crate::{
    cache::{oci::Layer, unpacked},
    dirs::Dirs,
    green::Green,
    stage::Stage,
};

/// What to build in place of a Containerfile too big for the runner.
#[derive(Debug)]
pub(crate) struct Compacted {
    pub(crate) containerfile: Utf8PathBuf,
    /// To be given on top of the Md's own
    pub(crate) contexts: BTreeSet<BuildContext>,
}

const MOUNT: &str = "--mount=from=";

/// What each `RUN` mounts from some stage, and where within it (`/`: all of it)
#[must_use]
fn mounted(blocks: &str) -> BTreeMap<&str, BTreeSet<&str>> {
    let mut mounted: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for line in blocks.lines() {
        let Some((from, source)) = mount_of(line) else { continue };
        let _ = mounted.entry(from).or_default().insert(source.unwrap_or("/"));
    }
    mounted
}

/// The stage and `source=` of a `  --mount=from=..,.. \\` line
#[must_use]
fn mount_of(line: &str) -> Option<(&str, Option<&str>)> {
    let spec = line.trim().strip_prefix(MOUNT)?.trim_end_matches('\\').trim_end();
    let (from, options) = spec.split_once(',').unwrap_or((spec, ""));
    let source = options.split(',').find_map(|option| option.strip_prefix("source="));
    Some((from, source))
}

/// Where what was mounted from a stage is now to be found
#[derive(Debug)]
struct Moved<'a> {
    /// The stage to mount from instead
    to: &'a str,
    /// And the dir, in there, standing for the former stage's root
    within: Option<&'a str>,
}

/// Has these mounts of `blocks` be from where `moved` says their stage now is.
#[must_use]
fn remounted(blocks: &str, moved: &BTreeMap<&str, Moved<'_>>) -> String {
    let mut remounted = String::with_capacity(blocks.len());
    for line in blocks.split_inclusive('\n') {
        let Some((from, source, Moved { to, within })) =
            mount_of(line).and_then(|(from, source)| Some((from, source, moved.get(from)?)))
        else {
            remounted.push_str(line);
            continue;
        };
        let (former, mut now) = (format!("{MOUNT}{from}"), format!("{MOUNT}{to}"));
        let mut line = line.to_owned();
        if let Some(dir) = within {
            match source {
                Some(source) => {
                    let within = format!(",source=/{dir}{}", source.trim_end_matches('/'));
                    line = line.replacen(&format!(",source={source}"), &within, 1);
                }
                None => now.push_str(&format!(",source=/{dir}")),
            }
        }
        remounted.push_str(&line.replacen(&former, &now, 1));
    }
    remounted
}

/// Whether what's mounted has a name no other result's files have: results may then be stacked
/// into one image. Files of a result are all within a dir named after it (e.g. `deps/` files'
/// names end with their crate's hash, build scripts' `OUT_DIR`s are under their package's dir):
/// all that is mounted is, but whole results or dirs.
#[must_use]
fn is_shareable(source: &str) -> bool {
    let mut parts = source.trim_start_matches('/').split('/');
    let (_, name) = (parts.next(), parts.next());
    name.is_some_and(|name| !name.is_empty())
}

/// How the results of replaced dependencies get to the runner
#[derive(Default)]
struct Given {
    contexts: BTreeSet<BuildContext>,
    /// Stages to declare, before anything mounts from them
    aliases: BTreeSet<String>,
    blocks: String,
}

impl Given {
    /// `blocks` mount from the output stages of the dependencies in `results`.
    async fn new(
        green: &Green,
        dirs: &Dirs,
        results: &[(Stage, Layer)],
        blocks: String,
    ) -> Result<Self> {
        let mounted = mounted(&blocks);
        let used: Vec<_> =
            results.iter().filter(|(stage, _)| mounted.contains_key(stage.as_str())).collect();

        let shared: Vec<_> = used
            .iter()
            .filter(|_| green.compactimages())
            .filter(|(stage, _)| mounted[stage.as_str()].iter().copied().all(is_shareable))
            .map(|&result| result.clone())
            .collect();
        let chunks = match dirs.chunks_holding(&shared) {
            Ok(chunks) => chunks,
            Err(e) => {
                warn!("giving results one by one: {e}");
                vec![]
            }
        };

        let mut given = Self::default();
        let mut moved = BTreeMap::new();
        for (stage, _) in &shared {
            let Some(chunk) = chunks.iter().find(|chunk| chunk.members.contains(stage)) else {
                continue;
            };
            let _ = moved.insert(stage.as_str(), Moved { to: chunk.alias.as_str(), within: None });
            given.contexts.insert(chunk.context.clone());
            given.aliases.insert(format!("FROM {} AS {}", chunk.context.name, chunk.alias));
        }
        if green.compactfolder() {
            let rest: Vec<_> = used
                .iter()
                .filter(|(stage, _)| !moved.contains_key(stage.as_str()))
                .map(|&result| result.clone())
                .collect();
            let unpacked = dirs.unpack(&rest).await;
            for (stage, layer) in &used {
                if unpacked.contains(stage) {
                    let within = Some(dirs.unpacked_dir(layer));
                    let _ = moved.insert(stage.as_str(), Moved { to: unpacked::ALIAS, within });
                }
            }
            if !unpacked.is_empty() {
                let name = Stage::unpacked();
                given.contexts.insert(BuildContext { name, uri: dirs.unpacked.clone() });
                given.aliases.insert(format!("FROM {} AS {}", unpacked::CONTEXT, unpacked::ALIAS));
            }
        }
        for (stage, layer) in used {
            if !moved.contains_key(stage.as_str())
                && let Some(context) = dirs.result_as_context(stage, &layer.result)?
            {
                given.contexts.insert(context);
            }
        }
        given.blocks = remounted(&blocks, &moved);
        Ok(given)
    }
}

impl Md {
    /// Writes beside `containerfile_path` a Containerfile where dependencies with a stored result
    /// aren't rebuilt. For when the whole one is too big for the runner.
    pub(crate) async fn compact(
        &self,
        green: &Green,
        mds: &[Rc<Self>],
        containerfile_path: &Utf8Path,
    ) -> Result<Option<Compacted>> {
        let true = green.runner.is_buildkit() else { return Ok(None) };
        let Some(ref dirs) = green.paths.dirs else { return Ok(None) };
        let true = green.compacts() else { return Ok(None) };
        // Stored results were made without the experiments that keep this run from storing any
        let true = green.keeps_results() else { return Ok(None) };

        let (mut replaced, mut results) = (BTreeSet::new(), vec![]);
        for md in mds {
            let stage = md.output_stage();
            // Only a result of the recipe it would be built with
            match dirs.layer_of(&dirs.result_of(&stage, md.recipe())) {
                Ok(Some(layer)) => {
                    replaced.insert(md.this);
                    results.push((stage, layer));
                }
                Ok(None) => info!("no result with a layout for {}: keeping its recipe", md.this),
                Err(e) => warn!("keeping the recipe of {}: {e}", md.this),
            }
        }
        if replaced.is_empty() {
            return Ok(None);
        }

        let blocks = Self::blocks_along_with_predecessors(
            [(self, mds)],
            &replaced,
            green.finalpathcomments(),
        );
        let Given { contexts, aliases, blocks } = Given::new(green, dirs, &results, blocks).await?;

        let mut containerfile = green.new_containerfile();
        for alias in aliases {
            containerfile.pushln(&alias);
        }
        containerfile.push(&blocks);

        let path = containerfile_path.with_extension("compact.Dockerfile");
        info!("compacting: {} of {} dependencies given as results", replaced.len(), mds.len());
        containerfile.write_to(&path)?;
        Ok(Some(Compacted { containerfile: path, contexts }))
    }
}

#[cfg(test)]
mod squeeze_play {
    use std::{collections::BTreeMap, rc::Rc};

    use camino::Utf8Path;

    use super::{Given, Moved, is_shareable, mounted, remounted};
    use crate::{
        cache::{compressing::head::Head, oci::Layer},
        dirs::Dirs,
        ext::sha256_hex,
        green::Green,
        md::{Md, MdId},
        runner::Runner,
        stage::Stage,
        sys::{Sys, TAR_MODE, fake::FakeFs, fs},
    };

    const BLOCKS: &str = "\
FROM rust-base AS dep-n-x
RUN \\
  --mount=from=out-1111111111111111,dst=/target/debug/deps/liba.rmeta,source=/deps/liba-1111111111111111.rmeta \\
  --mount=from=out-2222222222222222,source=/b-2222222222222222/out,dst=/target/debug/build/b-2222222222222222/out \\
  --mount=from=out-3333333333333333 \\
    echo --mount=from=out-1111111111111111
";

    #[test_case::test_case(&["compactcontexts"], ["out-1", "out-2", "out-3"]; "an image each")]
    #[test_case::test_case(&["compactfolder"], ["unpacked"; 3]; "folder")]
    #[test_case::test_case(&["compactimages"], ["chunk-", "chunk-", "out-3"]; "images")]
    #[test_case::test_case(&["compactfolder", "compactimages"], ["chunk-", "chunk-", "unpacked"]; "both")]
    #[tokio::test]
    async fn each_way_of_handing_results_over(experiments: &[&str], expected: [&str; 3]) {
        let _guard = Sys::install(Sys { fs: FakeFs::new(), ..Sys::fake() });
        let dirs = Dirs::faked();
        let experiment = experiments.iter().map(|&ex| ex.to_owned()).collect();
        let green = Green { experiment, ..Default::default() };

        // An empty tarball, compressed, with its head
        let tar = [0u8; 1024];
        let mut zst = Head::of(&tar).frame();
        zst.extend(ruzstd::encoding::compress_to_vec(
            tar.as_slice(),
            ruzstd::encoding::CompressionLevel::Fastest,
        ));
        let results: Vec<_> =
            ["out-1111111111111111", "out-2222222222222222", "out-3333333333333333"]
                .into_iter()
                .map(|name| {
                    let stage = Stage::new(name);
                    let result = dirs.result_of(&stage, &"c".repeat(64));
                    fs().create_dir_all(result.parent().unwrap()).unwrap();
                    fs().write_atomic_bytes(&result, &zst, TAR_MODE).unwrap();
                    let (digest, size) = (sha256_hex(&zst), zst.len() as u64);
                    let layer = Layer { result, digest, size, diff_id: "d".into() };
                    dirs.write_layout(&layer).unwrap();
                    (stage, layer)
                })
                .collect();
        let blocks = "\
  --mount=from=out-1111111111111111,dst=/a,source=/deps/liba.rmeta \\
  --mount=from=out-2222222222222222,source=/b-2222222222222222/out,dst=/b \\
  --mount=from=out-3333333333333333,dst=/c \\
";

        let given = Given::new(&green, &dirs, &results, blocks.to_owned()).await.unwrap();

        for (line, expected) in given.blocks.lines().zip(expected) {
            let from = line.trim().strip_prefix("--mount=from=").unwrap();
            let name = match expected {
                "chunk-" => "layers-",
                "unpacked" => "bundled",
                name => name,
            };
            assert!(from.starts_with(name), "{line}");
            assert!(given.contexts.iter().any(|c| c.name.starts_with(expected)), "{expected}");
        }
        let aliases = given.contexts.iter().filter(|c| !c.name.starts_with("out-")).count();
        assert_eq!(given.aliases.len(), aliases, "{:?}", given.aliases);
    }

    #[tokio::test]
    async fn compacting_hands_over_only_results_this_run_would_store() {
        let _guard = Sys::install(Sys { fs: FakeFs::new(), ..Sys::fake() });
        let dirs = Dirs::faked();
        let dep = Md::from(MdId::from(0x1111111111111111));
        let stage = dep.output_stage();
        let result = dirs.result_of(&stage, dep.recipe());
        fs().create_dir_all(result.parent().unwrap()).unwrap();
        fs().write_atomic_bytes(&result, b"a tarball", TAR_MODE).unwrap();
        dirs.write_layout(&Layer { result, digest: "abc".into(), size: 9, diff_id: "d".into() })
            .unwrap();
        fs().create_dir_all("/target".into()).unwrap();

        let md = Md::from(MdId::from(0x2222222222222222));
        let (mds, path) = ([Rc::new(dep)], Utf8Path::new("/target/b.Dockerfile"));
        let mut green = Green { runner: Runner::Docker, ..Default::default() };
        green.paths.dirs = Some(dirs);
        assert!(md.compact(&green, &mds, path).await.unwrap().is_none(), "not without one");

        green.experiment = vec!["compactcontexts".to_owned()];
        assert!(md.compact(&green, &mds, path).await.unwrap().is_some());

        // Its results got stored without this experiment
        green.experiment.push("incremental".to_owned());
        assert!(md.compact(&green, &mds, path).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn compacting_hands_over_only_results_of_the_recipes_to_build() {
        let _guard = Sys::install(Sys { fs: FakeFs::new(), ..Sys::fake() });
        let dirs = Dirs::faked();
        let dep = Md::from(MdId::from(0x1111111111111111));
        // Of another recipe than the dependency's
        let result = dirs.result_of(&dep.output_stage(), &"c".repeat(64));
        fs().create_dir_all(result.parent().unwrap()).unwrap();
        fs().write_atomic_bytes(&result, b"a tarball", TAR_MODE).unwrap();
        dirs.write_layout(&Layer { result, digest: "abc".into(), size: 9, diff_id: "d".into() })
            .unwrap();

        let md = Md::from(MdId::from(0x2222222222222222));
        let (mds, path) = ([Rc::new(dep)], Utf8Path::new("/target/b.Dockerfile"));
        let mut green = Green { runner: Runner::Docker, ..Default::default() };
        green.paths.dirs = Some(dirs);
        green.experiment = vec!["compactcontexts".to_owned()];
        assert!(md.compact(&green, &mds, path).await.unwrap().is_none());
    }

    #[test]
    fn mounts_are_found_then_moved() {
        let found = mounted(BLOCKS);
        assert_eq!(
            found,
            [
                ("out-1111111111111111", ["/deps/liba-1111111111111111.rmeta"].into()),
                ("out-2222222222222222", ["/b-2222222222222222/out"].into()),
                ("out-3333333333333333", ["/"].into()),
            ]
            .into()
        );

        let moved = |within| Moved { to: "layers-0", within };
        let layers = BTreeMap::from([("out-1111111111111111", moved(None))]);
        let expected =
            BLOCKS.replacen("--mount=from=out-1111111111111111,", "--mount=from=layers-0,", 1);
        assert_eq!(remounted(BLOCKS, &layers), expected);

        // Into dirs, with or without a source= to begin with
        let dirs: BTreeMap<_, _> = [
            ("out-1111111111111111", moved(Some("aa"))),
            ("out-2222222222222222", moved(Some("bb"))),
            ("out-3333333333333333", moved(Some("cc"))),
        ]
        .into();
        let expected = BLOCKS
            .replacen("from=out-1111111111111111,", "from=layers-0,", 1)
            .replace("source=/deps/", "source=/aa/deps/")
            .replace("from=out-2222222222222222,source=/b-", "from=layers-0,source=/bb/b-")
            .replace("from=out-3333333333333333 ", "from=layers-0,source=/cc ");
        assert_eq!(remounted(BLOCKS, &dirs), expected);
    }

    #[test_case::test_case("/deps/liba-1111111111111111.rmeta", true)]
    #[test_case::test_case("/proc-macro2-1111111111111111/build_script_build-1", true)]
    #[test_case::test_case("/b-2222222222222222/out", true)]
    #[test_case::test_case("/b-2222222222222222/out/x", true)]
    #[test_case::test_case("/deps", false)]
    #[test_case::test_case("/", false)]
    fn only_files_with_names_of_their_own_are_shareable(source: &str, shareable: bool) {
        assert_eq!(is_shareable(source), shareable);
    }
}
