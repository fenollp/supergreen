//! Results as `oci-layout://` build contexts: a result tarball is a valid image layer as is,
//! so an `out-<mdid>` stage's recipe can be swapped for an image made of that one (symlinked) layer.
//!
//! A result's layout is written as soon as the result is: the image's config needs the hash of
//! the uncompressed tarball, which results start with (see [`Head`]). So a missing layout gets
//! made again from the result: hashed, not decompressed. Results of former versions start with no
//! head: they get no layout, and aren't given as contexts.
//!
//! # On disk
//!
//! BuildKit takes no tarball file as a build context (`not a directory`), but it takes an image,
//! and a result is a valid image's layer. A layout is what makes it one:
//! ```text
//! $XDG_CACHE_HOME/cargo-green/
//! │
//! ├── results/d5/out-d579…-c0ff….tar.zst  ◄── the only big file ──────────────────┐
//! │                                                                             │
//! └── cas/d5/out-d579…-c0ff…/             one OCI layout per result             │
//!     ├── oci-layout     "this dir is an OCI layout, v1.0.0"                      │
//!     ├── index.json     "the image here is manifest 5508…"                       │
//!     ├── manifest       5508…   (ours, not OCI's: saves reading index.json)    │
//!     └── blobs/sha256/                                                         │
//!         ├── 5508…      image manifest                                         │
//!         ├── 0217…      image config                                           │
//!         └── e5e8…      symlink ───────────────────────────────────────────────┘
//!                        ../../../../../results/d5/out-d579…-c0ff….tar.zst
//! ```
//! `cas/` is bucketed and named as `results/` is: per stage and recipe. A layout is written aside
//! in its bucket then moved in place: what's there is whole.
//!
//! # How they point to each other
//!
//! ```text
//! --build-context=out-d579…=oci-layout://…/cas/d5/out-d579…-c0ff…@sha256:5508…
//!                                                                        │
//!           index.json ──lists──►  manifest 5508…  ◄─────────────────────┘
//!                                    │
//!                                    ├──► config 0217…   architecture, os,
//!                                    │                   diff_id = sha256(the .tar)
//!                                    │
//!                                    └──► layer  e5e8…   sha256(the .tar.zst)
//!                                                        = the result itself
//! ```
//! Both digests are computed while the result gets compressed: nothing is read back.
//!
//! # Many results
//!
//! One context per result gets slow to set up: see [`crate::md`]'s compaction for the other ways
//! results get handed over, all reading from these layouts.
//!
//! # What the context replaces
//!
//! ```text
//! full Containerfile:
//!   ADD source ──► RUN rustc (dep-n-…) ──► out-d579… ──► mounted by dependents
//!
//! compacted:
//!                            the image above = out-d579… ──► mounted by dependents
//!   (ADD and RUN are no longer needed, so they're left out)
//! ```
//!
//! # Why result tarballs are enough
//!
//! A dependent only refers to a dependency by the name of its output stage:
//! ```text
//! --mount=from=out-a39581e46fd24859,…,source=/deps/libasync_task-a39581e46fd24859.rmeta
//! ```
//! In the full Containerfile, `out-a395…` copies from `dep-n-async-task-…`, which runs `rustc` on
//! the downloaded source. A build context with the same name replaces `out-a395…` with a ready-made
//! image that has no inputs. BuildKit only runs what the target needs, so the download and `rustc`
//! steps are no longer reachable.
//!
//! This works because `rustc` needs a dependency's compiled files, not its source.
//! Where a step does mount a source, compaction keeps that stage.
//!
//! # Remote builders
//!
//! Should work unchanged. A `docker-container` builder can't see this host's filesystem: `buildx`
//! already sends it the layouts over the build connection. A remote builder would fetch any layer it
//! lacks the same way, and cache it by digest. The cost is the upload.
//! Untried with a remote machine.
//!
//! The same manifests pushed to a registry also work, as `docker-image://…@sha256:…` contexts:
//! the builder then fetches what it lacks by itself.

use std::{
    fmt::Display,
    io::{self, ErrorKind, Read},
    process,
};

use anyhow::{Result, anyhow};
use camino::{Utf8Path, Utf8PathBuf};
use log::info;
use serde_json::Value;
use sha2::Digest;

use crate::{
    cache::compressing::{Hashing, head::Head},
    dirs::Dirs,
    ext::{hex, sha256_hex},
    md::BuildContext,
    stage::Stage,
    sys::{TAR_MODE, fs},
};

/// What an image says of one of its layers, and where that stored result is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Layer {
    /// The stored result: results of a stage are as many as the recipes it was built with
    pub(crate) result: Utf8PathBuf,
    /// Of the compressed tarball
    pub(crate) digest: String,
    pub(crate) size: u64,
    /// Of the tarball, uncompressed
    pub(crate) diff_id: String,
}

impl Layer {
    /// What a stored result is, as a layer: hashed as it is, with the `diff_id` its head says.
    pub(crate) fn of_stored(result: Utf8PathBuf, zst: impl Read) -> io::Result<Self> {
        let mut zst = Hashing::new(zst);
        let Head { sha256, .. } = Head::read(&mut zst)?;
        let _ = io::copy(&mut zst, &mut io::sink())?;
        let Hashing { hasher, read: size, .. } = zst;
        Ok(Self { result, digest: hex(&hasher.finalize()), size, diff_id: hex(&sha256) })
    }
}

/// Holds the digest of the layout's manifest
pub(crate) const MANIFEST_DIGEST: &str = "manifest";

impl Dirs {
    /// The build context that stands for `stage`, if its `result` and layout were stored.
    pub(crate) fn result_as_context(
        &self,
        stage: &Stage,
        result: &Utf8Path,
    ) -> Result<Option<BuildContext>> {
        if !fs().exists(result) {
            return Ok(None);
        }
        let layout = self.layout(result);
        let digest = match fs().read_to_string(&layout.join(MANIFEST_DIGEST)) {
            Ok(digest) => digest,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(anyhow!("Failed reading OCI layout {layout}: {e}")),
        };
        let uri = layout_uri(&layout, &digest);
        Ok(Some(BuildContext { name: stage.clone(), uri }))
    }

    /// Named after the `result` it's the layout of
    #[must_use]
    fn layout(&self, result: &Utf8Path) -> Utf8PathBuf {
        let named = result.strip_prefix(&self.results).unwrap_or_else(|_| {
            Utf8Path::new(result.file_name().expect("PROOF: results are files"))
        });
        self.cas.join(named.as_str().trim_end_matches(".tar.zst"))
    }

    /// What the layout of `result` says of it, if both were stored.
    pub(crate) fn layer_of(&self, result: &Utf8Path) -> Result<Option<Layer>> {
        if !fs().exists(result) {
            return Ok(None);
        }
        let layout = self.layout(result);
        let errf = |e: &dyn Display| anyhow!("Failed reading OCI layout {layout}: {e}");
        let digest = match fs().read_to_string(&layout.join(MANIFEST_DIGEST)) {
            Ok(digest) => digest,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return self.layout_from_result(result).map(Some);
            }
            Err(e) => return Err(errf(&e)),
        };
        let blob = |digest: &str| -> Result<Value> {
            let blob = layout.join("blobs/sha256").join(digest);
            let json = fs().read_to_string(&blob).map_err(|e| errf(&e))?;
            serde_json::from_str(&json).map_err(|e| errf(&e))
        };
        let hex_of = |value: &Value| -> Result<String> {
            let digest = value.as_str().and_then(|digest| digest.strip_prefix("sha256:"));
            digest.map(ToOwned::to_owned).ok_or_else(|| errf(&"no sha256 digest"))
        };
        let manifest = blob(&digest)?;
        let config = blob(&hex_of(&manifest["config"]["digest"])?)?;
        let layer = &manifest["layers"][0];
        Ok(Some(Layer {
            result: result.to_owned(),
            digest: hex_of(&layer["digest"])?,
            size: layer["size"].as_u64().ok_or_else(|| errf(&"no layer size"))?,
            diff_id: hex_of(&config["rootfs"]["diff_ids"][0])?,
        }))
    }

    /// Makes the missing layout of `result`, from the `diff_id` its head notes.
    fn layout_from_result(&self, result: &Utf8Path) -> Result<Layer> {
        let errf = |e: io::Error| anyhow!("Failed reading result {result}: {e}");
        let zst = fs().open(result).map_err(errf)?;
        let layer = Layer::of_stored(result.to_owned(), zst).map_err(errf)?;
        self.write_layout(&layer)?;
        info!("made again the layout of {result}");
        Ok(layer)
    }

    /// (Re)writes the layout of the result `layer` describes.
    pub(crate) fn write_layout(&self, layer: &Layer) -> Result<()> {
        let layers = [layer.clone()];
        self.place_image(&self.layout(&layer.result), &Image::of(&layers), &layers, &[])
    }

    /// Writes at `layout` the OCI layout of an `image` made of the results of `layers`, along with
    /// our own `extra` files.
    pub(crate) fn place_image(
        &self,
        layout: &Utf8Path,
        image: &Image,
        layers: &[Layer],
        extra: &[(&str, &str)],
    ) -> Result<()> {
        let errf = |e| anyhow!("Failed writing OCI layout {layout}: {e}");

        // Written aside, next to where it goes, then moved in place: never seen partly written
        let parent = layout.parent().expect("PROOF: layouts are in dirs");
        fs().create_dir_all(parent).map_err(errf)?;
        let (new, old) = (aside(layout, "new"), aside(layout, "old"));
        for leftover in [&new, &old] {
            let _ = fs().remove_dir_all(leftover);
        }

        let blobs = new.join("blobs/sha256");
        fs().create_dir_all(&blobs).map_err(errf)?;
        for blob in [&image.config, &image.manifest] {
            fs().write_atomic(&blobs.join(sha256_hex(blob)), blob).map_err(errf)?;
        }

        // An OCI layout needs each tarball under a second name (its hash): a symlink provides that
        // without a second copy on disk (buildx follows it). Relative, so the cache dir can be moved.
        // Not mandatory: if linking fails we copy, at double the space.
        // (as seen from where it ends up, which is as deep as where it's made)
        for layer in layers {
            let result = &layer.result;
            let link = blobs.join(&layer.digest);
            let from = layout.join("blobs/sha256").join(&layer.digest);
            if fs().symlink_file(&up_to(&from, result), &link).is_err() {
                let mut copy = fs().atomic_writer(&link, TAR_MODE).map_err(errf)?;
                let _ = io::copy(&mut fs().open(result).map_err(errf)?, &mut copy).map_err(errf)?;
                copy.commit().map_err(errf)?;
            }
        }

        let ours = [
            ("oci-layout", r#"{"imageLayoutVersion":"1.0.0"}"#),
            ("index.json", image.index.as_str()),
            (MANIFEST_DIGEST, image.digest.as_str()),
        ];
        for (name, data) in ours.iter().chain(extra) {
            fs().write_atomic(&new.join(name), data).map_err(errf)?;
        }

        if fs().rename(&new, layout).is_ok() {
            return Ok(());
        }
        // There's one there already: made by another build just now, or of a result since replaced
        if fs().read_to_string(&layout.join(MANIFEST_DIGEST)).is_ok_and(|d| d == image.digest) {
            return fs().remove_dir_all(&new).map_err(errf);
        }
        // Moved aside first: removing it in place would let it be seen partly removed
        fs().rename(layout, &old).map_err(errf)?;
        fs().rename(&new, layout).map_err(errf)?;
        fs().remove_dir_all(&old).map_err(errf)
    }
}

/// The documents of an image, as an OCI layout holds them.
pub(crate) struct Image {
    config: String,
    manifest: String,
    /// Of the manifest: the image's
    pub(crate) digest: String,
    index: String,
}

impl Image {
    /// One image of these results, their tarballs being its layers.
    #[must_use]
    pub(crate) fn of(layers: &[Layer]) -> Self {
        let diff_ids: Vec<_> =
            layers.iter().map(|layer| format!(r#""sha256:{}""#, layer.diff_id)).collect();
        let config = format!(
            r#"{{"architecture":"{arch}","os":"linux","config":{{}},"rootfs":{{"type":"layers","diff_ids":[{diff_ids}]}}}}"#,
            arch = oci_arch(),
            diff_ids = diff_ids.join(","),
        );
        let entries: Vec<_> = layers
            .iter()
            .map(|Layer { digest, size, .. }| {
                format!(
                    r#"{{"mediaType":"application/vnd.oci.image.layer.v1.tar+zstd","digest":"sha256:{digest}","size":{size}}}"#
                )
            })
            .collect();
        let manifest = format!(
            r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:{config_digest}","size":{config_size}}},"layers":[{entries}]}}"#,
            config_digest = sha256_hex(&config),
            config_size = config.len(),
            entries = entries.join(","),
        );
        let digest = sha256_hex(&manifest);
        let index = format!(
            r#"{{"schemaVersion":2,"manifests":[{{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"sha256:{digest}","size":{size}}}]}}"#,
            size = manifest.len(),
        );
        Self { config, manifest, digest, index }
    }
}

/// The `oci-layout://` URI of the image at `layout`.
#[must_use]
pub(crate) fn layout_uri(layout: &Utf8Path, digest: &str) -> Utf8PathBuf {
    format!("oci-layout://{layout}@sha256:{digest}").into()
}

/// Where to work on what's to become `path`, before moving it in place.
#[must_use]
pub(crate) fn aside(path: &Utf8Path, what: &str) -> Utf8PathBuf {
    let name = path.file_name().unwrap_or_default();
    path.with_file_name(format!(".{name}.{}.{what}", process::id()))
}

/// Whether this is a dir some write works in (see [`aside`]): a leftover, unless being written right now.
#[must_use]
pub(crate) fn is_aside(path: &Utf8Path) -> bool {
    path.file_name().is_some_and(|name| name.starts_with('.'))
        && matches!(path.extension(), Some("new" | "old"))
}

/// `path` as seen from the dir `link` is in
fn up_to(link: &Utf8Path, path: &Utf8Path) -> Utf8PathBuf {
    let dir = link.parent().unwrap_or(link);
    let shared = dir.components().zip(path.components()).take_while(|(a, b)| a == b).count();
    let ups = dir.components().skip(shared).map(|_| "..");
    ups.chain(path.components().skip(shared).map(|c| c.as_str())).collect()
}

// NOTE: builds are given `--platform=local`: buildx resolves that on the client, so this machine's
// architecture matches what the build asks for. Asking the builder would be wrong.
// A deliberately mislabelled `arm64` image was accepted without complaint (amd64 builder).
// `os` is always `linux`: untried from macOS.
fn oci_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        arch => arch,
    }
}

#[test]
fn results_become_contexts_once_stored_with_their_layout() {
    use crate::sys::{Sys, fake::FakeFs};

    let fakefs = FakeFs::new();
    let _guard = Sys::install(Sys { fs: fakefs.clone(), ..Sys::fake() });
    let (dirs, stage) = (Dirs::faked(), Stage::new("out-3333333333333333"));
    let result = dirs.result_of(&stage, &"c".repeat(64));
    assert_eq!(dirs.result_as_context(&stage, &result).unwrap(), None);

    fs().create_dir_all(result.parent().unwrap()).unwrap();
    fs().write_atomic_bytes(&result, b"a tarball", TAR_MODE).unwrap();
    assert_eq!(dirs.result_as_context(&stage, &result).unwrap(), None, "no layout");
    assert!(dirs.layer_of(&result).is_err(), "no head to make one from");

    let layer = |digest: &str| Layer {
        result: result.clone(),
        digest: digest.into(),
        size: 9,
        diff_id: "d".into(),
    };
    dirs.write_layout(&layer("abc")).unwrap();
    assert_eq!(dirs.layer_of(&result).unwrap(), Some(layer("abc")));
    let context = dirs.result_as_context(&stage, &result).unwrap().unwrap();
    assert_eq!(context.name, stage);
    // Named after its result: one per recipe
    let layout = "/cas/33/out-3333333333333333-cccccccccccccccc";
    assert!(context.uri.as_str().starts_with(&format!("oci-layout://{layout}@sha256:")));
    assert_eq!(
        fs().read_link(&Utf8Path::new(layout).join("blobs/sha256/abc")).unwrap(),
        "../../../../../results/33/out-3333333333333333-cccccccccccccccc.tar.zst"
    );

    // A result stored anew gets its layout anew
    dirs.write_layout(&layer("def")).unwrap();
    assert_ne!(dirs.result_as_context(&stage, &result).unwrap(), Some(context));
    assert!(!fs().exists(&Utf8Path::new(layout).join("blobs/sha256/abc")), "replaced whole");

    // Writing the same again changes nothing
    let context = dirs.result_as_context(&stage, &result).unwrap();
    dirs.write_layout(&layer("def")).unwrap();
    assert_eq!(dirs.result_as_context(&stage, &result).unwrap(), context);

    // With nothing left aside
    let bucket = Utf8Path::new("/cas/33");
    assert_eq!(fs().read_dir(bucket).unwrap(), [Utf8Path::new(layout)]);
}

#[test]
fn a_missing_layout_is_made_from_the_result() {
    use ruzstd::encoding::compress_to_vec;

    use crate::{
        cache::compressing::LEVEL,
        sys::{Sys, fake::FakeFs},
    };

    let _guard = Sys::install(Sys { fs: FakeFs::new(), ..Sys::fake() });
    let (dirs, stage) = (Dirs::faked(), Stage::new("out-3333333333333333"));
    let result = dirs.result_of(&stage, &"c".repeat(64));
    let tar = [0u8; 1024];
    let mut zst = Head::of(&tar).frame();
    zst.extend_from_slice(&compress_to_vec(tar.as_slice(), LEVEL));
    fs().create_dir_all(result.parent().unwrap()).unwrap();
    fs().write_atomic_bytes(&result, &zst, TAR_MODE).unwrap();

    let layer = Layer {
        result: result.clone(),
        digest: sha256_hex(&zst),
        size: zst.len() as u64,
        diff_id: sha256_hex(tar),
    };
    assert_eq!(dirs.layer_of(&result).unwrap(), Some(layer.clone()));
    assert!(dirs.result_as_context(&stage, &result).unwrap().is_some(), "now with a layout");
    assert_eq!(dirs.layer_of(&result).unwrap(), Some(layer), "read from it");
}
