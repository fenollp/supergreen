//! Results grouped into images of many layers, one tarball each: the runner is given far fewer
//! build contexts than there are results, and it syncs its databases to disk for each context.
//!
//! An image is never changed once made, and is reused whole by whatever needs any of its results:
//! the runner then already has its layers unpacked. Holding more than needed is harmless, as
//! mounts name files, whose names are unique across results (they hold their crate's metadata hash).
//!
//! ```text
//! $XDG_CACHE_HOME/cargo-green/cas/chunks/<manifest digest>/
//!     an OCI layout, as results' own, whose manifest lists many layers
//!     members      each of these: "<stage> <layer digest> <result>" (under the results dir)
//! ```
//! Why not extend an image instead of making another: layers following a changed one get unpacked
//! again.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::ErrorKind,
};

use anyhow::{Result, anyhow};
use camino::{Utf8Path, Utf8PathBuf};
use log::{info, warn};

use crate::{
    cache::oci::{Image, Layer, is_aside, layout_uri},
    dirs::Dirs,
    md::BuildContext,
    stage::Stage,
    sys::fs,
};

/// Below overlayfs' 500 stacked layers: the lowerdir list of a mount must also fit in a page
/// (4096B), and BuildKit's snapshotter spends ~10B per layer ("12345/fs:"), else mounting fails
/// with "mount options is too long".
pub(crate) const MAX_LAYERS: usize = 400;

const MEMBERS: &str = "members";

/// A chunk's results, as (stage, layer digest), and where these are stored
type Members = BTreeMap<(Stage, String), Utf8PathBuf>;

/// An image of many results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Chunk {
    pub(crate) context: BuildContext,
    /// The one stage to mount from: mounting the context itself costs one load per mount
    pub(crate) alias: Stage,
    /// Needed results found in it
    pub(crate) members: BTreeSet<Stage>,
}

impl Chunk {
    fn new(root: &Utf8Path, digest: &str, members: BTreeSet<Stage>) -> Result<Self> {
        let short = digest.get(..16).unwrap_or(digest);
        let name = Stage::chunk(short)?;
        let uri = layout_uri(&root.join(digest), digest);
        let alias = Stage::layers(short)?;
        Ok(Self { context: BuildContext { name, uri }, alias, members })
    }
}

impl Dirs {
    /// Images holding all `needed` results: stored ones where possible, new ones for the rest.
    /// Each result is found in at least one.
    pub(crate) fn chunks_holding(&self, needed: &[(Stage, Layer)]) -> Result<Vec<Chunk>> {
        let root = self.cas.join("chunks");
        let mut stored = self.stored_chunks(&root)?;
        // A stage has as many results as recipes it was built with: the needed one is the digest
        let wanted = |(stage, layer): &(Stage, Layer)| (stage.clone(), layer.digest.clone());
        let mut missing: BTreeSet<(Stage, String)> = needed.iter().map(wanted).collect();
        let mut chunks = vec![];
        let mut checked = BTreeMap::new();

        // Greedily, the one holding the most of what's still missing
        loop {
            let best = stored
                .iter()
                .map(|(digest, members)| {
                    (members.keys().filter(|member| missing.contains(member)).count(), digest)
                })
                .filter(|(held, _)| *held != 0)
                .max()
                .map(|(_, digest)| digest.clone());
            let Some(digest) = best else { break };
            let members = stored.remove(&digest).expect("PROOF: just found");

            // All of an image's layers get loaded: each must still be the result it was made of
            let sound = members.iter().all(|((_, layer), result)| {
                let now = checked.entry(result.clone()).or_insert_with(|| {
                    self.layer_of(result).ok().flatten().map(|layer| layer.digest)
                });
                now.as_ref() == Some(layer)
            });
            if !sound {
                info!("not reusing chunk {digest}: some of its results are gone or changed");
                continue;
            }
            let held = members.into_keys().filter(|member| missing.remove(member));
            chunks.push(Chunk::new(&root, &digest, held.map(|(stage, _)| stage).collect())?);
        }
        let reused = chunks.len();

        let rest: Vec<_> = needed.iter().filter(|r| missing.contains(&wanted(r))).collect();
        for results in rest.chunks(MAX_LAYERS) {
            let layers: Vec<_> = results.iter().map(|(_, layer)| layer.clone()).collect();
            let image = Image::of(&layers);
            let members: String = (results.iter())
                .map(|(stage, l)| {
                    let result = l.result.strip_prefix(&self.results).unwrap_or(&l.result);
                    format!("{stage} {} {result}\n", l.digest)
                })
                .collect();
            self.place_image(&root.join(&image.digest), &image, &layers, &[(MEMBERS, &members)])?;
            let members = results.iter().map(|(stage, _)| stage.clone()).collect();
            chunks.push(Chunk::new(&root, &image.digest, members)?);
        }

        info!(
            "{} results in {} images: {reused} reused, {} new",
            needed.len(),
            chunks.len(),
            chunks.len() - reused
        );
        Ok(chunks)
    }

    /// Each stored chunk's members (with their layers' digests) and their results, by manifest
    /// digest.
    fn stored_chunks(&self, root: &Utf8Path) -> Result<BTreeMap<String, Members>> {
        let entries = match fs().read_dir(root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(e) => return Err(anyhow!("Failed `ls {root}`: {e}")),
        };
        let mut chunks = BTreeMap::new();
        for chunk in entries.iter().filter(|entry| !is_aside(entry)) {
            let Some(digest) = chunk.file_name() else { continue };
            let members = match fs().read_to_string(&chunk.join(MEMBERS)) {
                Ok(members) => members,
                Err(e) => {
                    warn!("ignoring chunk {chunk}: {e}");
                    continue;
                }
            };
            let lines = members.lines().count();
            let members: Members = members
                .lines()
                .filter_map(|line| {
                    let mut fields = line.split(' ');
                    let (stage, layer, result) = (fields.next()?, fields.next()?, fields.next()?);
                    let member = (Stage::read_back(stage)?, layer.to_owned());
                    Some((member, self.results.join(result)))
                })
                .collect();
            // Made by a version that didn't note results: these may be of other recipes now
            if members.len() != lines {
                info!("not reusing chunk {digest}: its results aren't all known");
                continue;
            }
            // Made by a version stacking more: it would fail to mount
            if members.len() > MAX_LAYERS {
                info!("not reusing chunk {digest}: {} layers is too many", members.len());
                continue;
            }
            let _ = chunks.insert(digest.to_owned(), members);
        }
        Ok(chunks)
    }
}

#[cfg(test)]
mod chunky_monkey {
    use super::{Chunk, MAX_LAYERS};
    use crate::{
        cache::oci::Layer,
        dirs::Dirs,
        stage::Stage,
        sys::{Sys, TAR_MODE, fake::FakeFs, fs},
    };

    fn stored(n: usize, digest: &str) -> (Stage, Layer) {
        let (dirs, stage) = (Dirs::faked(), Stage::new(&format!("out-{n:016x}")));
        let result = dirs.result_of(&stage, &"c".repeat(64));
        fs().create_dir_all(result.parent().unwrap()).unwrap();
        fs().write_atomic_bytes(&result, b"a tarball", TAR_MODE).unwrap();
        let (digest, diff_id) = (format!("{digest}{n}"), format!("d{n}"));
        let layer = Layer { result, digest, size: 9, diff_id };
        dirs.write_layout(&layer).unwrap();
        (stage, layer)
    }

    fn names(chunks: &[Chunk]) -> Vec<&str> {
        chunks.iter().map(|chunk| chunk.context.name.as_str()).collect()
    }

    #[test]
    fn results_are_grouped_then_their_images_reused() {
        let _guard = Sys::install(Sys { fs: FakeFs::new(), ..Sys::fake() });
        let dirs = Dirs::faked();
        let all: Vec<_> = (0..MAX_LAYERS + 3).map(|n| stored(n, "a")).collect();

        let first = dirs.chunks_holding(&all[..2]).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].members.len(), 2);
        assert!(first[0].context.uri.as_str().starts_with("oci-layout:///cas/chunks/"));

        // Same results, same image; and when only some of its results are needed
        assert_eq!(dirs.chunks_holding(&all[..2]).unwrap(), first);
        let some = dirs.chunks_holding(&all[1..2]).unwrap();
        assert_eq!(some[0].context, first[0].context);
        assert_eq!(some[0].members, [all[1].0.clone()].into(), "only what's needed");

        // Only what's missing goes in new ones, which hold no more than they may
        let more = dirs.chunks_holding(&all).unwrap();
        assert_eq!(more.iter().map(|c| c.members.len()).collect::<Vec<_>>(), [2, MAX_LAYERS, 1]);
        assert_eq!(names(&more)[0], names(&first)[0]);
    }

    #[test]
    fn images_of_too_many_layers_are_made_again() {
        use super::MEMBERS;

        let _guard = Sys::install(Sys { fs: FakeFs::new(), ..Sys::fake() });
        let dirs = Dirs::faked();
        let all: Vec<_> = (0..=MAX_LAYERS).map(|n| stored(n, "a")).collect();

        // As made by a version stacking more
        let big = "b".repeat(64);
        let members: String = (all.iter())
            .map(|(stage, l)| {
                let result = l.result.strip_prefix(&dirs.results).unwrap();
                format!("{stage} {} {result}\n", l.digest)
            })
            .collect();
        fs().create_dir_all(&dirs.cas.join("chunks").join(&big)).unwrap();
        fs().write(&dirs.cas.join("chunks").join(&big).join(MEMBERS), &members).unwrap();

        let chunks = dirs.chunks_holding(&all).unwrap();
        assert!(!names(&chunks).contains(&format!("chunk-{}", &big[..16]).as_str()));
        assert_eq!(chunks.iter().map(|c| c.members.len()).collect::<Vec<_>>(), [MAX_LAYERS, 1]);
    }

    #[test]
    fn images_with_a_changed_result_are_left_alone() {
        let _guard = Sys::install(Sys { fs: FakeFs::new(), ..Sys::fake() });
        let dirs = Dirs::faked();
        let both = [stored(1, "a"), stored(2, "a")];
        let first = dirs.chunks_holding(&both).unwrap();

        // One of its results is rebuilt, differently
        let again = [both[0].clone(), stored(2, "b")];
        let second = dirs.chunks_holding(&again[..1]).unwrap();
        assert_ne!(names(&second), names(&first));
        assert_eq!(second[0].members.len(), 1);

        // Or is gone
        fs().remove_file(&both[0].1.result).unwrap();
        let third = dirs.chunks_holding(&again[1..]).unwrap();
        assert_eq!(third[0].members, [again[1].0.clone()].into());
    }
}
