//! With the `unpackedresults` experiment: dependencies with a stored result aren't rebuilt, nor
//! taken from the runner's cache. Each one's output stage is made of its result instead:
//!
//! ```text
//! FROM unpacked AS bundled
//!
//! FROM scratch AS out-d579…
//! COPY --link --from=bundled /<sha256 of its result>/ /
//! ```
//! That stage holds the very files its recipe's would, so the `RUN`s mounting from it get the same
//! cache keys as with the whole Containerfile (they are made of the content mounted and of how
//! mounts spread over stages, which this keeps). The runner then starts building at the first
//! crate without a result, and the Containerfile only holds recipes from there on.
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
    stage::Stage,
};

impl Md {
    /// Writes beside `containerfile_path` a Containerfile where dependencies with a stored result
    /// are given as such. `None` when not experimenting, or when none has a result.
    pub(crate) async fn given_results(
        &self,
        green: &Green,
        mds: &[Rc<Self>],
        containerfile_path: &Utf8Path,
    ) -> Result<Option<Compacted>> {
        let true = green.unpackedresults() else { return Ok(None) };
        let true = green.runner.is_buildkit() else { return Ok(None) };
        let Some(ref dirs) = green.paths.dirs else { return Ok(None) };
        // Stored results were made without the experiments that keep this run from storing any
        let true = green.keeps_results() else { return Ok(None) };

        let (mut results, mut ids) = (vec![], BTreeMap::new());
        for md in mds {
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
        let compose = |needed: &BTreeSet<String>| {
            let mut blocks = format!("FROM {CONTEXT} AS {ALIAS}\n\n");
            let mut visited = BTreeSet::new(); // Only ever asked what it holds, never iterated
            for md in mds {
                if let Some(dir) = given.get(&md.this) {
                    let out = md.output_stage();
                    let kept = md.own_blocks().filter(|(name, _)| needed.contains(*name));
                    append_blocks(&mut blocks, &mut visited, kept);
                    blocks.push_str(&format!(
                        "FROM scratch AS {out}\nCOPY --link --from={ALIAS} /{dir}/ /\n\n"
                    ));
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
            let blocks = compose(&needed);
            let (defined, used) = stages_of(&blocks);
            let missing: Vec<_> =
                used.difference(&defined).filter(|name| givens.contains(*name)).cloned().collect();
            let before = needed.len();
            needed.extend(missing);
            if needed.len() == before {
                return blocks; // All that's missing is either images or already there
            }
        }
    }
}

/// The stages these blocks define, and the ones they use (some of these may be images).
#[must_use]
fn stages_of(blocks: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    let (mut defined, mut used) = (BTreeSet::new(), BTreeSet::new());
    for line in blocks.lines() {
        let words: Vec<_> = line.split_whitespace().collect();
        if let ["FROM", rest @ ..] = words.as_slice() {
            // FROM [--platform=..] <stage or image> [AS <name>]
            let mut rest = rest.iter().skip_while(|word| word.starts_with("--"));
            if let Some(from) = rest.next() {
                let _ = used.insert((*from).to_owned());
            }
            if let (Some(&"AS"), Some(name)) = (rest.next(), rest.next()) {
                let _ = defined.insert((*name).to_owned());
            }
        }
        for word in words {
            let flags = word.strip_prefix("--mount=").unwrap_or(word);
            if let Some(from) = flags
                .split(',')
                .find_map(|kv| kv.strip_prefix("from="))
                .or_else(|| word.strip_prefix("--from="))
            {
                let _ = used.insert(from.to_owned());
            }
        }
    }
    (defined, used)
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
    let (given, kept) = (md_of(0x1111111111111111), md_of(0x2222222222222222));
    let given_dir = "e5e8".to_owned();
    let blocks = md_of(0x3333333333333333).blocks_given(
        &[Rc::new(given.clone()), Rc::new(kept)],
        &[(given.this(), given_dir)].into(),
    );
    assert_eq!(
        blocks,
        "\
FROM unpacked AS bundled

FROM scratch AS out-1111111111111111
COPY --link --from=bundled /e5e8/ /

FROM rust AS dep-2222222222222222
RUN rustc
FROM scratch AS out-2222222222222222
COPY --link --from=dep-2222222222222222 /t /

FROM rust AS dep-3333333333333333
RUN rustc
FROM scratch AS out-3333333333333333
COPY --link --from=dep-3333333333333333 /t /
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
FROM scratch AS out-1111111111111111
COPY --link --from=bundled /e5e8/ /

FROM rust AS run-x
RUN --mount=from=cratesio-libc-0.2.177,dst=/s ./build
"
    );
}

#[test]
fn stages_are_told_from_images() {
    let (defined, used) = stages_of(
        "\
FROM --platform=$BUILDPLATFORM docker.io/library/rust:1 AS rust-base
FROM rust-base AS dep-x
RUN --mount=from=src-x,dst=/s \\
  --mount=type=cache,dst=/c true
FROM scratch AS out-x
COPY --link --from=dep-x /t /
",
    );
    assert_eq!(defined, ["dep-x", "out-x", "rust-base"].map(str::to_owned).into());
    assert_eq!(
        used,
        ["dep-x", "docker.io/library/rust:1", "rust-base", "scratch", "src-x"]
            .map(str::to_owned)
            .into()
    );
}
