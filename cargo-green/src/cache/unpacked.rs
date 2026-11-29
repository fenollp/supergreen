//! Results unpacked on this host, all handed to the runner as one local build context:
//!
//! ```text
//! $XDG_CACHE_HOME/cargo-green/unpacked/<layer digest>/deps/libitoa-….rlib
//! ```
//! ```text
//! --build-context=unpacked=$XDG_CACHE_HOME/cargo-green/unpacked
//!
//! FROM unpacked AS bundled
//! RUN --mount=from=bundled,source=/<layer digest>/deps/libitoa-….rlib,dst=…
//! ```
//! `buildx` sends the runner only what gets mounted, and only what changed since last time. No layer
//! gets unpacked there, and nothing is done per result. On the other hand the runner's copy follows
//! the last build, and results are twice on this host (all of it safe to delete at any time).
//!
//! # Why dirs are named after their result's content
//!
//! What `buildx` takes for unchanged is a file of same name, size, mtime, mode and device numbers:
//! its content isn't looked at, nor are its ctime, inode or extended attributes, and `--no-cache`
//! changes nothing to that. Two results of same name (and, say, of same size) would then be
//! confused. Content being part of the name, no name is ever reused for other bytes.
//!
//! Neither the dirs' names nor the files' own are part of `RUN --mount`'s cache keys: these are made
//! of the content found there (names within a mounted dir, modes, owners, extended attributes and
//! bytes, not mtimes) and of the `dst=`.
//!
//! They are also made of how mounts spread over distinct sources: a `RUN` mounting two results from
//! this one context isn't a cache hit for it mounting each from its own stage, nor the other way
//! around. See [`crate::md::Compacted`].

use std::{io::Read, num::NonZero, thread::available_parallelism};

use anyhow::{Result, anyhow, bail};
use async_tar::{Archive as TarArchive, EntryType};
use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use futures::{StreamExt, stream};
use log::{info, warn};
use ruzstd::decoding::StreamingDecoder;
use sha2::{Digest, Sha256};
use tokio::{io::AsyncReadExt, task::spawn_blocking};

use crate::{
    cache::{
        compressing::head::Head,
        oci::{Layer, aside},
    },
    dirs::Dirs,
    ext::hex,
    stage::Stage,
    sys::fs,
};

/// The build context's name
pub(crate) const CONTEXT: &str = "unpacked";

/// The one stage to mount from: mounting the context itself costs one load per mount
pub(crate) const ALIAS: &str = "bundled";

const DIR_MODE: u32 = 0o755;

impl Dirs {
    /// Where (under [`Dirs::unpacked`]) the result which `layer` describes gets unpacked to.
    #[must_use]
    pub(crate) fn unpacked_dir<'a>(&self, layer: &'a Layer) -> &'a str {
        &layer.digest
    }

    /// Has these results unpacked, a few at once. Returns the ones that now are.
    pub(crate) async fn unpack(&self, results: &[(Stage, Layer)]) -> Vec<Stage> {
        let jobs = available_parallelism().map_or(1, NonZero::get);
        let mut unpacking = stream::iter(results)
            .map(|(stage, layer)| async move {
                (stage, self.unpack_one(stage, layer).await.map_err(|e| (layer, e)))
            })
            .buffer_unordered(jobs);
        let mut unpacked = vec![];
        while let Some((stage, outcome)) = unpacking.next().await {
            match outcome {
                Ok(()) => unpacked.push(stage.clone()),
                Err((layer, e)) => warn!("unable to unpack {stage} ({}): {e}", layer.digest),
            }
        }
        info!("{} of {} results unpacked", unpacked.len(), results.len());
        unpacked
    }

    async fn unpack_one(&self, stage: &Stage, layer: &Layer) -> Result<()> {
        let dir = self.unpacked.join(self.unpacked_dir(layer));
        // Only ever moved in place whole
        if fs().is_dir(&dir) {
            return Ok(());
        }

        let result = self.result_from_stage(stage);
        let mut zst = fs().open(&result).map_err(|e| anyhow!("Failed reading {result}: {e}"))?;
        let expected = layer.digest.clone();
        // Off this thread: results get decompressed in parallel
        let tar = spawn_blocking(move || {
            let mut compressed = vec![];
            let _ = zst.read_to_end(&mut compressed)?;
            let digest = hex(&Sha256::digest(&compressed));
            if digest != expected {
                bail!("Corrupt result: its digest is {digest}")
            }
            let (head, rest) = Head::read(compressed.as_slice())?;
            let mut decoder = StreamingDecoder::new(rest)?;
            let mut tar = vec![];
            let _ = match head {
                Some(head) => head.checking(decoder).read_to_end(&mut tar)?,
                None => decoder.read_to_end(&mut tar)?,
            };
            Ok(tar)
        })
        .await??;

        let new = aside(&dir, "new");
        let _ = fs().remove_dir_all(&new);
        untar(&tar, &new).await?;
        if let Err(e) = fs().rename(&new, &dir) {
            let _ = fs().remove_dir_all(&new);
            // Another build was quicker
            if !fs().is_dir(&dir) {
                bail!("Failed moving {new} to {dir}: {e}")
            }
        }
        Ok(())
    }
}

/// Writes the entries of `tar` under `dir`, with their modes: the exporter's, whatever our umask.
async fn untar(tar: &[u8], dir: &Utf8Path) -> Result<()> {
    let mkdir = |path: &Utf8Path| -> Result<()> {
        let errf = |e| anyhow!("Failed `mkdir {path}`: {e}");
        fs().create_dir_all(path).map_err(errf)?;
        fs().set_mode(path, DIR_MODE).map_err(errf)
    };
    mkdir(dir)?;

    let errf = |e| anyhow!("Failed unTARing into {dir}: {e}");
    let archive = TarArchive::new(tar);
    let mut entries = archive.entries().map_err(errf)?;
    while let Some(entry) = entries.next().await {
        let mut entry = entry.map_err(errf)?;
        let name = entry.path().map_err(errf)?;
        let name: Utf8PathBuf = Utf8PathBuf::from(
            name.to_str().ok_or_else(|| anyhow!("Not UTF-8: {}", name.display()))?,
        );
        if !name.components().all(|c| matches!(c, Utf8Component::Normal(_))) {
            bail!("Unexpected path in result: {name}")
        }
        let path = dir.join(&name);
        let mode = entry.header().mode().map_err(errf)?;
        // The dirs leading there have their own entries, before this one
        match entry.header().entry_type() {
            EntryType::Directory => {
                mkdir(&path)?;
                fs().set_mode(&path, mode & 0o777).map_err(errf)?;
            }
            EntryType::Regular => {
                let mut data = vec![];
                let _ = entry.read_to_end(&mut data).await.map_err(errf)?;
                fs().write_atomic_bytes(&path, &data, mode & 0o777).map_err(errf)?;
                fs().set_mode(&path, mode & 0o777).map_err(errf)?;
            }
            EntryType::Symlink => {
                let target = entry.header().link_name().map_err(errf)?;
                let target = target.as_deref().and_then(|target| target.to_str());
                let target =
                    target.ok_or_else(|| anyhow!("Symlink to nowhere in result: {name}"))?;
                fs().symlink_file(target.into(), &path).map_err(errf)?;
            }
            other => bail!("Unexpected {other:?} in result: {name}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod pandoras_box {
    use async_tar::{Builder as TarBuilder, EntryType, Header};
    use camino::Utf8Path;
    use ruzstd::encoding::compress_to_vec;

    use crate::{
        cache::{
            compressing::{LEVEL, head::Head},
            oci::Layer,
        },
        dirs::Dirs,
        ext::sha256_hex,
        stage::Stage,
        sys::{Sys, TAR_MODE, fake::FakeFs, fs},
    };

    async fn tarball() -> Vec<u8> {
        let mut tar = TarBuilder::new(vec![]);
        for (path, kind, mode, data) in [
            ("out/", EntryType::Directory, 0o755, ""),
            ("out/exe", EntryType::Regular, 0o755, "run me"),
            ("out/lib", EntryType::Regular, 0o644, "link me"),
            ("out/link", EntryType::Symlink, 0o777, ""),
        ] {
            let mut header = Header::new_gnu();
            header.set_entry_type(kind);
            header.set_mode(mode);
            header.set_size(data.len() as u64);
            if kind == EntryType::Symlink {
                header.set_link_name("lib").unwrap();
            }
            header.set_cksum();
            tar.append_data(&mut header, path, data.as_bytes()).await.unwrap();
        }
        let tar = tar.into_inner().await.unwrap();
        // As results are stored: headed
        let mut zst = Head::of(&tar).frame();
        zst.extend_from_slice(&compress_to_vec(tar.as_slice(), LEVEL));
        zst
    }

    #[tokio::test]
    async fn results_unpack_whole_with_their_modes_or_not_at_all() {
        let _guard = Sys::install(Sys { fs: FakeFs::new(), ..Sys::fake() });
        let (dirs, stage) = (Dirs::faked(), Stage::new("out-5555555555555555"));
        let zst = tarball().await;
        let result = dirs.result_from_stage(&stage);
        fs().create_dir_all(result.parent().unwrap()).unwrap();
        fs().write_atomic_bytes(&result, &zst, TAR_MODE).unwrap();
        let layer = |digest: String| Layer { digest, size: 1, diff_id: "d".into() };

        // Not what it was said to be
        assert!(dirs.unpack(&[(stage.clone(), layer("abc".into()))]).await.is_empty());
        assert!(!fs().exists(&dirs.unpacked.join("abc")));

        let results = [(stage.clone(), layer(sha256_hex(&zst)))];
        for _again in 0..2 {
            assert_eq!(dirs.unpack(&results).await, std::slice::from_ref(&stage));
        }
        let dir = dirs.unpacked.join(dirs.unpacked_dir(&results[0].1));
        assert_eq!(fs().read_to_string(&dir.join("out/lib")).unwrap(), "link me");
        assert_eq!(fs().mode(&dir.join("out/exe")).unwrap(), 0o755);
        assert_eq!(fs().mode(&dir.join("out/lib")).unwrap(), 0o644);
        assert_eq!(fs().read_link(&dir.join("out/link")).unwrap(), Utf8Path::new("lib"));
        assert_eq!(fs().read_dir(&dirs.unpacked).unwrap(), [dir]);
    }
}
