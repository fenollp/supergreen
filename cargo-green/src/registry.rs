//! Pulls images from their registry (OCI distribution API), into a root filesystem.

use std::{process::Stdio, time::Duration};

use anyhow::{Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use log::{info, warn};
use reqwest::{Client, StatusCode, header};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{io::AsyncWriteExt, process::Command};
use url::Url;

use crate::{
    bwrap::{locked, rm_rf},
    ext::hex,
    image_uri::ImageUri,
};

const ACCEPT: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";

/// An image's files, all its layers applied, and its config's `Env`
pub(crate) struct Image {
    pub(crate) rootfs: Utf8PathBuf,
    pub(crate) env: Vec<(String, String)>,
}

#[derive(Deserialize)]
struct Manifest {
    #[serde(default)]
    manifests: Vec<Platformed>,
    config: Option<Descriptor>,
    #[serde(default)]
    layers: Vec<Descriptor>,
}

#[derive(Deserialize)]
struct Platformed {
    digest: String,
    platform: Option<Platform>,
}

#[derive(Deserialize)]
struct Platform {
    architecture: String,
    os: String,
    #[serde(default)]
    variant: String,
}

#[derive(Deserialize)]
struct Descriptor {
    digest: String,
}

#[derive(Deserialize)]
struct Config {
    config: Option<ConfigConfig>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ConfigConfig {
    #[serde(default)]
    env: Vec<String>,
}

/// `host/path:tag@digest` -> (`host/path`, `tag`)
#[must_use]
fn path_and_tag(image: &str) -> (&str, &str) {
    let image = image.split_once('@').map_or(image, |(named, _)| named);
    match image.rsplit_once(':') {
        Some((path, tag)) if !tag.contains('/') => (path, tag),
        _ => (image, "latest"),
    }
}

/// The host's architecture and its variant, as images (and Go) name them
///
/// Only Linux hosts run this runner. Rust names these differently: x86_64 is amd64, arm is
/// 32-bit ARM (taken as v7, which official toolchains target)...
#[must_use]
pub(crate) fn goarch() -> (&'static str, &'static str) {
    match std::env::consts::ARCH {
        "x86_64" => ("amd64", ""),
        "aarch64" => ("arm64", ""),
        "x86" => ("386", ""),
        "arm" => ("arm", "v7"),
        "powerpc64" if cfg!(target_endian = "little") => ("ppc64le", ""),
        "loongarch64" => ("loong64", ""),
        arch => (arch, ""), // riscv64, s390x, ...
    }
}

struct Registry {
    client: Client,
    /// Where the API is
    base: String,
    repo: String,
    token: Option<String>,
}

/// Where to pull `img` from, in order: Docker Hub's images from its `mirrors` first (as BuildKit
/// does), as many jobs pulling from Docker Hub soon get `429 Too Many Requests`.
fn sources(img: &ImageUri, mirrors: &[String]) -> Result<Vec<Registry>> {
    let host = img.host();
    let (path, _) = path_and_tag(img.noscheme());
    let repo = path.strip_prefix(&format!("{host}/")).unwrap_or(path);
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| anyhow!("Cannot create HTTP(s) client: {e}"))?;
    let at = |api: &str| {
        // A mirror may have a path: public.ecr.aws/docker
        let (api, repo) = match api.split_once('/') {
            Some((api, prefix)) => (api, format!("{}/{repo}", prefix.trim_matches('/'))),
            None => (api, repo.to_owned()),
        };
        let scheme =
            if api.starts_with("localhost") || api.starts_with("127.") { "http" } else { "https" };
        let base = format!("{scheme}://{api}/v2/{repo}");
        Registry { client: client.clone(), base, repo, token: None }
    };
    if host != "docker.io" {
        return Ok(vec![at(host)]);
    }
    Ok(mirrors.iter().map(|mirror| at(mirror)).chain([at("registry-1.docker.io")]).collect())
}

impl Registry {
    async fn get(&mut self, path: &str, accept: &str) -> Result<reqwest::Response> {
        let url = format!("{}/{path}", self.base);
        for _ in 0..2 {
            let mut req = self.client.get(&url).header(header::ACCEPT, accept);
            if let Some(token) = &self.token {
                req = req.bearer_auth(token);
            }
            let rep = req.send().await.map_err(|e| anyhow!("Failed GETing {url}: {e}"))?;
            if rep.status() == StatusCode::UNAUTHORIZED && self.token.is_none() {
                self.token = Some(self.authenticate(&rep).await?);
                continue;
            }
            if !rep.status().is_success() {
                bail!("Failed GETing {url}: {}", rep.status())
            }
            return Ok(rep);
        }
        bail!("Unauthorized to GET {url}")
    }

    /// Anonymous pull token, from what `WWW-Authenticate: Bearer realm=..,service=..` says
    async fn authenticate(&self, rep: &reqwest::Response) -> Result<String> {
        let Some(challenge) = rep.headers().get(header::WWW_AUTHENTICATE) else {
            bail!("{} asks for authentication, without saying how", self.base)
        };
        let challenge = challenge.to_str().unwrap_or_default();
        let Some(params) = challenge.strip_prefix("Bearer ") else {
            bail!("Unsupported authentication {challenge:?} for {}", self.base)
        };
        let param = |name: &str| {
            params.split(',').find_map(|kv| {
                let (k, v) = kv.trim().split_once('=')?;
                (k == name).then(|| v.trim_matches('"').to_owned())
            })
        };
        let Some(realm) = param("realm") else { bail!("No realm in {challenge:?}") };
        let mut query = vec![("scope", format!("repository:{}:pull", self.repo))];
        if let Some(service) = param("service") {
            query.push(("service", service));
        }

        #[derive(Deserialize)]
        struct Token {
            token: Option<String>,
            access_token: Option<String>,
        }
        let url = Url::parse_with_params(&realm, &query)
            .map_err(|e| anyhow!("Bad realm {realm:?}: {e}"))?;
        let rep = self.client.get(url).send().await;
        let rep = rep.map_err(|e| anyhow!("Failed GETing a token from {realm}: {e}"))?;
        let Token { token, access_token } = serde_json::from_slice(
            &rep.bytes().await.map_err(|e| anyhow!("Failed GETing a token: {e}"))?,
        )
        .map_err(|e| anyhow!("Bad token from {realm}: {e}"))?;
        token.or(access_token).ok_or_else(|| anyhow!("No token from {realm}"))
    }

    /// A manifest's bytes, checked against `digest` when given
    async fn manifest(&mut self, reference: &str) -> Result<(String, Vec<u8>)> {
        let rep = self.get(&format!("manifests/{reference}"), ACCEPT).await?;
        let bytes = rep.bytes().await.map_err(|e| anyhow!("Failed reading manifest: {e}"))?;
        let digest = format!("sha256:{}", hex(&Sha256::digest(&bytes)));
        if reference.starts_with("sha256:") && reference != digest {
            bail!("Manifest {reference} of {} came as {digest}", self.repo)
        }
        Ok((digest, bytes.to_vec()))
    }

    /// Downloads a blob into `dst`, checking its digest
    async fn blob(&mut self, digest: &str, dst: &Utf8Path) -> Result<()> {
        let Some(hexed) = digest.strip_prefix("sha256:") else {
            bail!("Unsupported digest {digest:?}")
        };
        let mut rep = self.get(&format!("blobs/{digest}"), "*/*").await?;
        let tmp = dst.with_extension(format!("tmp-{}", std::process::id()));
        let mut f = tokio::fs::File::create(&tmp)
            .await
            .map_err(|e| anyhow!("Failed creating {tmp}: {e}"))?;
        let mut hasher = Sha256::new();
        while let Some(chunk) =
            rep.chunk().await.map_err(|e| anyhow!("Failed GETing {digest}: {e}"))?
        {
            hasher.update(&chunk);
            f.write_all(&chunk).await.map_err(|e| anyhow!("Failed writing {tmp}: {e}"))?;
        }
        f.flush().await?;
        drop(f);
        let got = hex(&hasher.finalize());
        if got != hexed {
            let _ = std::fs::remove_file(&tmp);
            bail!("Blob {digest} of {} came as sha256:{got}", self.repo)
        }
        std::fs::rename(&tmp, dst).map_err(|e| anyhow!("Failed renaming {tmp}: {e}"))
    }
}

/// Pulls `image` (e.g. `docker.io/library/debian:trixie-slim@sha256:..`), once, under `cache`:
/// from the first of its sources that has it.
pub(crate) async fn pull(cache: &Utf8Path, image: &str, mirrors: &[String]) -> Result<Image> {
    let img = ImageUri::try_new(format!("docker-image://{image}"))
        .map_err(|e| anyhow!("Unsupported image {image:?}: {e}"))?;
    if img.locked() && std::fs::exists(images(cache, img.digest()).join(CONFIG))? {
        return pulled(&images(cache, img.digest()), image);
    }

    let mut errors = vec![];
    for mut registry in sources(&img, mirrors)? {
        match pull_from(&mut registry, cache, &img, image).await {
            Ok(pulled) => return Ok(pulled),
            Err(e) => {
                warn!("Failed pulling {image} from {}: {e}", registry.base);
                errors.push(e.to_string());
            }
        }
    }
    bail!("Failed pulling {image}: {}", errors.join(", then "))
}

async fn pull_from(
    registry: &mut Registry,
    cache: &Utf8Path,
    img: &ImageUri,
    image: &str,
) -> Result<Image> {
    // Every wrapper wants its stages' images, many at once: one of them pulls each image,
    // others wait for it then read it off disk, as later ones do, without asking any registry.
    let (dir, _lock, fetched) = if img.locked() {
        let dir = images(cache, img.digest());
        if std::fs::exists(dir.join(CONFIG))? {
            return pulled(&dir, image);
        }
        let lock = locked(&dir.with_extension("lock")).await?;
        (dir, lock, None)
    } else {
        warn!("Pulling {image} by tag: it isn't locked to a digest");
        let (digest, bytes) = registry.manifest(path_and_tag(img.noscheme()).1).await?;
        let dir = images(cache, &digest);
        let lock = locked(&dir.with_extension("lock")).await?;
        (dir, lock, Some(bytes))
    };
    let config_path = dir.join(CONFIG);

    if !std::fs::exists(&config_path)? {
        info!("pulling {image} from {} into {dir}", registry.base);
        let bytes = match fetched {
            Some(bytes) => bytes,
            None => registry.manifest(img.digest()).await?.1,
        };
        let manifest = platform_manifest(registry, bytes, image).await?;
        let Some(config) = manifest.config else { bail!("No config in manifest of {image}") };

        let blobs = cache.join("blobs");
        std::fs::create_dir_all(&blobs).map_err(|e| anyhow!("Failed `mkdir -p {blobs}`: {e}"))?;
        let rootfs = dir.join("rootfs");
        rm_rf(&dir).await?;
        std::fs::create_dir_all(&rootfs).map_err(|e| anyhow!("Failed `mkdir -p {rootfs}`: {e}"))?;
        for Descriptor { digest } in &manifest.layers {
            let blob = blobs.join(digest.replace(':', "-"));
            if !std::fs::exists(&blob)? {
                registry.blob(digest, &blob).await?;
            }
            apply_layer(&blob, &rootfs).await?;
        }
        let config_blob = blobs.join(config.digest.replace(':', "-"));
        if !std::fs::exists(&config_blob)? {
            registry.blob(&config.digest, &config_blob).await?;
        }
        // Written last, and whole: its presence says the image is all there
        let tmp = config_path.with_extension(format!("tmp-{}", std::process::id()));
        std::fs::copy(&config_blob, &tmp)
            .map_err(|e| anyhow!("Failed copying {config_blob}: {e}"))?;
        std::fs::rename(&tmp, &config_path).map_err(|e| anyhow!("Failed renaming {tmp}: {e}"))?;
    }
    pulled(&dir, image)
}

/// The host platform's manifest, from an image's manifest (`bytes`) or its index
async fn platform_manifest(
    registry: &mut Registry,
    bytes: Vec<u8>,
    image: &str,
) -> Result<Manifest> {
    let manifest: Manifest =
        serde_json::from_slice(&bytes).map_err(|e| anyhow!("Bad manifest of {image}: {e}"))?;
    if manifest.manifests.is_empty() {
        return Ok(manifest);
    }
    let Some(Platformed { digest, .. }) = manifest.manifests.iter().find(|m| {
        m.platform.as_ref().is_some_and(|p| {
            let (arch, variant) = goarch();
            p.os == "linux"
                && p.architecture == arch
                && (variant.is_empty() || p.variant == variant)
        })
    }) else {
        bail!("No linux/{} image in {image}", goarch().0)
    };
    let (_, bytes) = registry.manifest(digest).await?;
    serde_json::from_slice(&bytes).map_err(|e| anyhow!("Bad manifest {digest} of {image}: {e}"))
}

/// Where an image's layers are, by digest, and its config's `Env`: without downloading layers
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Layers {
    /// Where the registry that served its manifest serves its blobs, e.g.
    /// `https://mirror.gcr.io/v2/library/debian/blobs`
    pub(crate) blobs: String,
    /// The repository's path on that registry, e.g. `library/debian`
    pub(crate) repo: String,
    /// Bottom first, e.g. `sha256:..`
    pub(crate) digests: Vec<String>,
    pub(crate) env: Vec<(String, String)>,
}

/// Lists a locked `image`'s layers (for the host's platform), once, under `cache`: from the first
/// of its sources that has it.
pub(crate) async fn layers(cache: &Utf8Path, image: &str, mirrors: &[String]) -> Result<Layers> {
    let img = ImageUri::try_new(format!("docker-image://{image}"))
        .map_err(|e| anyhow!("Unsupported image {image:?}: {e}"))?;
    if !img.locked() {
        bail!("Unsupported image {image}: not locked to a digest")
    }
    // As with pulls: one wrapper lists each image, the others then read that off disk
    let path = cache.join("layers").join(format!("{}.json", img.digest().replace(':', "-")));
    let read = || -> Option<Layers> { serde_json::from_slice(&std::fs::read(&path).ok()?).ok() };
    if let Some(layers) = read() {
        return Ok(layers);
    }
    let _lock = locked(&path.with_extension("lock")).await?;
    if let Some(layers) = read() {
        return Ok(layers);
    }

    let mut errors = vec![];
    for mut registry in sources(&img, mirrors)? {
        match layers_from(&mut registry, cache, &img, image).await {
            Ok(layers) => {
                let json = serde_json::to_vec(&layers)?;
                let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
                std::fs::write(&tmp, json).map_err(|e| anyhow!("Failed writing {tmp}: {e}"))?;
                std::fs::rename(&tmp, &path).map_err(|e| anyhow!("Failed renaming {tmp}: {e}"))?;
                return Ok(layers);
            }
            Err(e) => {
                warn!("Failed listing layers of {image} from {}: {e}", registry.base);
                errors.push(e.to_string());
            }
        }
    }
    bail!("Failed listing layers of {image}: {}", errors.join(", then "))
}

async fn layers_from(
    registry: &mut Registry,
    cache: &Utf8Path,
    img: &ImageUri,
    image: &str,
) -> Result<Layers> {
    info!("listing layers of {image} from {}", registry.base);
    let (_, bytes) = registry.manifest(img.digest()).await?;
    let manifest = platform_manifest(registry, bytes, image).await?;
    let Some(config) = manifest.config else { bail!("No config in manifest of {image}") };
    let blobs = cache.join("blobs");
    std::fs::create_dir_all(&blobs).map_err(|e| anyhow!("Failed `mkdir -p {blobs}`: {e}"))?;
    let config_blob = blobs.join(config.digest.replace(':', "-"));
    if !std::fs::exists(&config_blob)? {
        registry.blob(&config.digest, &config_blob).await?;
    }
    Ok(Layers {
        blobs: format!("{}/blobs", registry.base),
        repo: registry.repo.clone(),
        digests: manifest.layers.into_iter().map(|Descriptor { digest }| digest).collect(),
        env: config_env(&config_blob, image)?,
    })
}

/// An image config's `Env`
fn config_env(path: &Utf8Path, image: &str) -> Result<Vec<(String, String)>> {
    let config = std::fs::read(path).map_err(|e| anyhow!("Failed reading {path}: {e}"))?;
    let Config { config } =
        serde_json::from_slice(&config).map_err(|e| anyhow!("Bad config of {image}: {e}"))?;
    Ok(config
        .map(|c| c.env)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|kv| kv.split_once('=').map(|(k, v)| (k.to_owned(), v.to_owned())))
        .collect())
}

const CONFIG: &str = "config.json";

/// Where an image (its index or manifest `digest`) gets pulled
#[must_use]
fn images(cache: &Utf8Path, digest: &str) -> Utf8PathBuf {
    cache.join("images").join(digest.replace(':', "-"))
}

/// An image pulled into `dir`
fn pulled(dir: &Utf8Path, image: &str) -> Result<Image> {
    Ok(Image { rootfs: dir.join("rootfs"), env: config_env(&dir.join(CONFIG), image)? })
}

/// Applies a layer (a possibly compressed tarball) onto `rootfs`: first what its whiteouts
/// remove of lower layers, then its files.
async fn apply_layer(blob: &Utf8Path, rootfs: &Utf8Path) -> Result<()> {
    let out = Command::new("tar")
        .arg("-tf")
        .arg(blob)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| anyhow!("Failed listing {blob}: {e}"))?;
    if !out.status.success() {
        bail!("Failed listing {blob}: {}", String::from_utf8_lossy(&out.stderr))
    }
    for path in String::from_utf8_lossy(&out.stdout).lines() {
        let path = path.trim_start_matches("./");
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
        if name == ".wh..wh..opq" {
            let dir = rootfs.join(dir);
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    rm_rf(&Utf8PathBuf::try_from(entry.path())?).await?;
                }
            }
        } else if let Some(hidden) = name.strip_prefix(".wh.") {
            rm_rf(&rootfs.join(dir).join(hidden)).await?;
        }
    }

    // As an unprivileged user: owners aren't kept, devices can't be created
    let out = Command::new("tar")
        .arg("-xf")
        .arg(blob)
        .arg("-C")
        .arg(rootfs)
        .args(["--no-same-owner", "--preserve-permissions", "--delay-directory-restore"])
        .args(["--exclude=.wh.*", "--exclude=./dev/*", "--exclude=dev/*"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| anyhow!("Failed extracting {blob}: {e}"))?;
    if !out.status.success() {
        bail!("Failed extracting {blob}: {}", String::from_utf8_lossy(&out.stderr))
    }
    Ok(())
}

#[test]
fn paths_and_tags() {
    assert_eq!(
        path_and_tag("docker.io/library/debian:trixie-slim@sha256:ab"),
        ("docker.io/library/debian", "trixie-slim")
    );
    assert_eq!(path_and_tag("localhost:5000/a/b@sha256:ab"), ("localhost:5000/a/b", "latest"));
    assert_eq!(path_and_tag("localhost:5000/a/b:t"), ("localhost:5000/a/b", "t"));
}

#[test]
fn docker_hub_through_its_mirrors() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default(); // As main does
    let bases = |img: &str| -> Vec<(String, String)> {
        let img = ImageUri::try_new(format!("docker-image://{img}")).unwrap();
        let mirrors = ["mirror.gcr.io".to_owned(), "public.ecr.aws/docker/".to_owned()];
        sources(&img, &mirrors).unwrap().into_iter().map(|r| (r.base, r.repo)).collect()
    };
    assert_eq!(
        bases("docker.io/tonistiigi/xx@sha256:ab"),
        [
            ("https://mirror.gcr.io/v2/tonistiigi/xx", "tonistiigi/xx"),
            ("https://public.ecr.aws/v2/docker/tonistiigi/xx", "docker/tonistiigi/xx"),
            ("https://registry-1.docker.io/v2/tonistiigi/xx", "tonistiigi/xx"),
        ]
        .map(|(b, r)| (b.to_owned(), r.to_owned()))
    );
    assert_eq!(
        bases("localhost:5000/a/b:t"),
        [("http://localhost:5000/v2/a/b".to_owned(), "a/b".to_owned())]
    );
}

#[cfg(test)]
mod sources_for_all {
    use proptest::prelude::*;

    use super::sources;
    use crate::image_uri::ImageUri;

    proptest! {
        #[test]
        fn docker_hub_last_after_mirrors_in_order(
            repo in "[a-z0-9]{1,8}/[a-z0-9]{1,8}",
            mirrors in prop::collection::vec("[a-z]{1,8}\\.[a-z]{2,3}(/[a-z]{1,8})?", 0..4),
        ) {
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
            let img = ImageUri::try_new(format!("docker-image://docker.io/{repo}:t")).unwrap();
            let got = sources(&img, &mirrors).unwrap();
            prop_assert_eq!(got.len(), mirrors.len() + 1);
            for (registry, mirror) in got.iter().zip(&mirrors) {
                // A mirror's path goes before the repository
                let (host, prefix) = mirror.split_once('/').unwrap_or((mirror, ""));
                prop_assert_eq!(&registry.base, &format!("https://{host}/v2/{}", registry.repo));
                prop_assert_eq!(&registry.repo, &format!("{prefix}{}{repo}", if prefix.is_empty() { "" } else { "/" }));
            }
            let hub = got.last().unwrap();
            prop_assert_eq!(&hub.base, &format!("https://registry-1.docker.io/v2/{repo}"));
        }
    }
}

#[cfg(test)]
mod listing {
    use camino::Utf8PathBuf;

    use super::{Layers, layers};

    #[tokio::test]
    async fn listed_layers_are_read_off_disk_without_asking() {
        let cache =
            std::env::temp_dir().join(format!("cargo-green-test-layers-{}", std::process::id()));
        let cache = Utf8PathBuf::try_from(cache).unwrap();
        let listed = Layers {
            blobs: "https://mirror.gcr.io/v2/library/debian/blobs".to_owned(),
            repo: "library/debian".to_owned(),
            digests: vec!["sha256:aa".to_owned()],
            env: vec![("PATH".to_owned(), "/bin".to_owned())],
        };
        std::fs::create_dir_all(cache.join("layers")).unwrap();
        std::fs::write(cache.join("layers/sha256-cedb.json"), serde_json::to_vec(&listed).unwrap())
            .unwrap();
        // No such registry: only the disk gets read
        let got = layers(&cache, "nowhere.invalid/library/debian:t@sha256:cedb", &[]).await;
        let unlocked = layers(&cache, "nowhere.invalid/library/debian:t", &[]).await;
        std::fs::remove_dir_all(&cache).unwrap();
        assert_eq!(got.unwrap(), listed);
        assert!(unlocked.unwrap_err().to_string().contains("not locked"));
    }
}
