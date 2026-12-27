use std::{convert::Infallible, ffi::OsStr, fmt, str::FromStr, sync::LazyLock, time::Duration};

use anyhow::{Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use indexmap::IndexSet;
use log::{info, warn};
use serde::{Deserialize, Serialize};
use serde_with::{DeserializeFromStr, SerializeDisplay};
use url::{Host, Url};
use version_compare::Version;

use crate::{
    all_our_envs::{
        BUILDKIT_HOST, BUILDX_BUILDER, BUILDX_CONFIG, CARGOGREEN_BUILDER_IMAGE, CARGOGREEN_RUNNER,
    },
    build::transient,
    buildkitd,
    green::Green,
    image_uri::{ImageUri, fetch_digest},
    proxies::Proxies,
    redact::Vars,
    remote::{Pooled, RemoteDaemon, TlsFiles, shadow_buildx_config},
    retrier::Retrier,
    runner::Runner,
    runner_limits::{GcPolicy, keeping, reserving, total_du},
    sys::fs,
    tmp,
};

/// TODO: move to `:rootless`
static BUILDKIT_IMAGE: LazyLock<ImageUri> =
    LazyLock::new(|| ImageUri::try_new("docker-image://docker.io/moby/buildkit:latest").unwrap());

/// Not a Release Candidate
///
/// <https://github.com/moby/buildkit/tags>
static LATEST_BUILDKIT: LazyLock<Version> =
    LazyLock::new(|| Version::from(include_str!("../latest_buildkit.txt").trim()).unwrap());

#[test]
fn uses_version_newer_or_equal_to() {
    assert!(Version::from("2").is_some_and(|ref v| v >= &LATEST_BUILDKIT));
}

/// Name of the builder we manage when building with the local daemon.
const MANAGED: &str = "supergreen";

/// The builder we manage.
/// A buildx builder is bound to the endpoint it was created against.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Managed {
    name: String,
    driver: Driver,
    endpoint: Option<Url>,
    /// For a `tcp://` endpoint
    tls: Option<TlsFiles>,
}

impl Default for Managed {
    fn default() -> Self {
        Self {
            name: MANAGED.to_owned(),
            driver: Driver::DockerContainer,
            endpoint: None,
            tls: None,
        }
    }
}

impl RemoteDaemon {
    /// * `$BUILDKIT_HOST` (any scheme): a `remote` builder for that BuildKit daemon
    /// * `$DOCKER_HOST`: a `docker-container` builder on that daemon, named after its address
    /// * `$DOCKER_HOST` set to the default local socket: same as unset, see [Managed::default]
    ///
    /// Remote daemons are reached through our connection pool, when there is one.
    fn managed(&self, pooled: Option<&Url>) -> Managed {
        let url = self.url();
        let (driver, modifier) = match self {
            Self::Docker { .. }
                if (url.scheme(), url.path()) == ("unix", "/var/run/docker.sock") =>
            {
                return Managed::default();
            }
            Self::Docker { .. } => (Driver::DockerContainer, ""),
            Self::BuildKit { .. } => (Driver::Remote, "-buildkit"),
        };

        let suffix: String = url[url::Position::BeforeUsername..]
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || "_.-".contains(c) { c } else { '_' })
            .collect();
        Managed {
            name: format!("{MANAGED}{modifier}-{}", suffix.trim_matches('_')),
            driver,
            endpoint: Some(pooled.unwrap_or(url).clone()),
            // The pool handles TLS
            tls: if pooled.is_some() { None } else { self.tls().cloned() },
        }
    }
}

#[cfg(test)]
mod craft {
    use url::Url;

    use super::RemoteDaemon;
    use crate::{
        builder::{Driver, Managed},
        redact::Vars,
    };

    fn url(addr: &str) -> Url {
        Url::parse(addr).unwrap()
    }

    fn mgd(addr: &str) -> Managed {
        RemoteDaemon::from_env(&Vars::from([(DOCKER_HOST!(), addr)]))
            .unwrap()
            .unwrap()
            .managed(None)
    }

    /// buildx records endpoints verbatim and existing builders get matched against ours:
    /// typical addresses must come out as given, else builders get re-created.
    #[test_case::test_case("ssh://h"; "ssh no path")]
    #[test_case::test_case("ssh://h/"; "ssh root path")]
    #[test_case::test_case("ssh://Me@BIG:2222/run/docker.sock"; "ssh with all")]
    #[test_case::test_case("tcp://10.0.0.2:2375"; "tcp ipv4")]
    #[test_case::test_case("tcp://[::1]:2375"; "tcp ipv6")]
    #[test_case::test_case("tcp://Host.Example:2376"; "tcp mixed case")]
    #[test_case::test_case("unix:///run/user/1000/docker.sock"; "unix")]
    fn managed_endpoints_are_verbatim(addr: &str) {
        assert_eq!(mgd(addr).endpoint.as_ref().map(Url::as_str), Some(addr));
    }

    /// Where parsing normalizes an address, the builder keeps its name (derived from the
    /// normalized address too): it gets re-created once at most, never duplicated.
    #[test_case::test_case("tcp://h:02375", "tcp://h:2375"; "port leading zeros")]
    #[test_case::test_case("tcp://[0:0::1]:2375", "tcp://[::1]:2375"; "ipv6 uncompressed")]
    #[test_case::test_case(" ssh://h ", "ssh://h"; "surrounding spaces")]
    fn managed_endpoints_normalized(addr: &str, normalized: &str) {
        assert_eq!(mgd(addr).endpoint.as_ref().map(Url::as_str), Some(normalized));
        assert_eq!(mgd(addr).name, mgd(normalized).name);
    }

    #[test]
    fn managed_builders() {
        fn with_sock<const N: usize>(env: [(&str, &str); N], sock: Option<&Url>) -> Managed {
            let remote = RemoteDaemon::from_env(&Vars::from(env)).unwrap();
            remote.map(|d| d.managed(sock)).unwrap_or_default()
        }

        let sock = url("unix:///run/user/1000/cargo-green/pool-1234.sock");
        for (env, name) in [
            ([(DOCKER_HOST!(), "ssh://big")], "supergreen-big"),
            ([(BUILDKIT_HOST!(), "ssh://big")], "supergreen-buildkit-big"),
        ] {
            let ours = with_sock(env, Some(&sock));
            assert_eq!((ours.name.as_str(), ours.endpoint.as_ref()), (name, Some(&sock)));
        }

        fn with<const N: usize>(env: [(&str, &str); N]) -> Managed {
            with_sock(env, None)
        }

        assert_eq!(with([]), Managed::default());
        assert_eq!(with([(DOCKER_HOST!(), "unix:///var/run/docker.sock")]), Managed::default());
        assert_eq!(
            with([(DOCKER_HOST!(), "unix:///run/user/1000/docker.sock")]),
            Managed {
                name: "supergreen-run_user_1000_docker.sock".into(),
                driver: Driver::DockerContainer,
                endpoint: Some(url("unix:///run/user/1000/docker.sock")),
                tls: None,
            }
        );
        assert_eq!(
            with([(BUILDKIT_HOST!(), "unix:///run/buildkit/buildkitd.sock")]),
            Managed {
                name: "supergreen-buildkit-run_buildkit_buildkitd.sock".into(),
                driver: Driver::Remote,
                endpoint: Some(url("unix:///run/buildkit/buildkitd.sock")),
                tls: None,
            }
        );
        assert_eq!(
            with([(DOCKER_HOST!(), "ssh://BIG")]),
            Managed {
                name: "supergreen-BIG".into(),
                driver: Driver::DockerContainer,
                endpoint: Some(url("ssh://BIG")),
                tls: None,
            }
        );
        assert_eq!(
            with([(DOCKER_HOST!(), "ssh://BIG/var/run/docker.sock")]),
            Managed {
                name: "supergreen-BIG_var_run_docker.sock".into(),
                driver: Driver::DockerContainer,
                endpoint: Some(url("ssh://BIG/var/run/docker.sock")),
                tls: None,
            }
        );
        assert_eq!(
            with([(BUILDKIT_HOST!(), "unix:///var/run/docker.sock")]),
            Managed {
                name: "supergreen-buildkit-var_run_docker.sock".into(),
                driver: Driver::Remote,
                endpoint: Some(url("unix:///var/run/docker.sock")),
                tls: None,
            }
        );
        assert_eq!(
            with([(DOCKER_HOST!(), "tcp://10.0.0.2:2375")]),
            Managed {
                name: "supergreen-10.0.0.2_2375".into(),
                driver: Driver::DockerContainer,
                endpoint: Some(url("tcp://10.0.0.2:2375")),
                tls: None,
            }
        );
        assert_eq!(
            with([(BUILDKIT_HOST!(), "ssh://me@ter/run/bk.sock")]),
            Managed {
                name: "supergreen-buildkit-me_ter_run_bk.sock".into(),
                driver: Driver::Remote,
                endpoint: Some(url("ssh://me@ter/run/bk.sock")),
                tls: None,
            }
        );
    }
}

#[derive(Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub(crate) struct Builder {
    #[doc = envdocs!(BUILDX_BUILDER)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "builder-name")]
    pub(crate) name: Option<String>,

    #[doc = envdocs!(CARGOGREEN_BUILDER_IMAGE)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "builder-image")]
    pub(crate) image: Option<ImageUri>,

    /// Shows which driver the configured builder uses.
    ///
    /// Defaults to [Driver::Docker].
    ///
    /// See <https://docs.docker.com/build/drivers/>
    /// * <https://docs.docker.com/build/drivers/docker-container/>
    /// * <https://docs.docker.com/build/drivers/remote/>
    /// * <https://docs.docker.com/build/drivers/kubernetes/>
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "builder-driver")]
    pub(crate) driver: Option<Driver>,

    /// Builder container ID
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "id")]
    pub(crate) id: Option<String>,

    /// Builder container data directory
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "data")]
    pub(crate) data: Option<Utf8PathBuf>,
}

impl Builder {
    pub(crate) fn is_default(&self) -> bool {
        self.driver.as_ref().is_none_or(|d| *d == Driver::default())
    }
}

/// <https://docs.docker.com/build/builders/drivers/>
#[derive(Clone, Debug, Default, PartialEq, Eq, SerializeDisplay, DeserializeFromStr)]
pub(crate) enum Driver {
    /// <https://docs.docker.com/build/builders/drivers/docker/>
    #[default]
    Docker,
    /// <https://docs.docker.com/build/builders/drivers/docker-container/#qemu>
    DockerContainer,
    /// <https://docs.docker.com/build/builders/drivers/remote/>
    Remote,
    /// Not an exhaustive list: future-proof (e.g. `"kubernetes"`)
    Other(String),
}

/// As `docker buildx` names them
impl fmt::Display for Driver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Docker => "docker",
            Self::DockerContainer => "docker-container",
            Self::Remote => "remote",
            Self::Other(driver) => driver,
        })
    }
}

impl FromStr for Driver {
    type Err = Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "docker" => Self::Docker,
            "docker-container" => Self::DockerContainer,
            "remote" => Self::Remote,
            _ => Self::Other(s.to_owned()),
        })
    }
}

/// A builder ready to be created, see [`Green::prepare_builder`]
#[must_use]
/// What a buildkitd of ours runs with
pub(crate) struct Daemon {
    /// Its config, only read when creating it
    pub(crate) cfg: Option<Utf8PathBuf>,
    /// Whether it uses the host's network, to reach local registries
    pub(crate) host_network: bool,
    pub(crate) img: ImageUri,
}

pub(crate) struct Prepared {
    /// `docker buildx create`'s
    args: Vec<String>,
    /// Its BuildKit daemon's config, only read when creating it
    cfg: Option<Utf8PathBuf>,
    /// What its daemon runs, unless that's not up to us
    img: Option<ImageUri>,
}

impl Green {
    /// The builder we manage, given where builds go
    pub(crate) fn managed(&self, remote: Option<&RemoteDaemon>) -> Managed {
        let pooled = self.pool.as_ref().map(|Pooled { addr, .. }| addr);
        remote.map(|d| d.managed(pooled)).unwrap_or_default()
    }

    /// The proxy settings our builder runs with, for BuildKit's own downloads: see [`Proxies`]
    pub(crate) fn builder_proxies(&self, ours: &Managed, remote: Option<&RemoteDaemon>) -> Proxies {
        if ours.driver != Driver::DockerContainer {
            return Proxies::default();
        }
        Proxies::for_daemon(&self.env, remote)
    }

    /// Lets builders we do not manage use our connection pool, see [`shadow_buildx_config`].
    fn maybe_shadow_buildx_config(&mut self, remote: Option<&RemoteDaemon>) -> Result<()> {
        let Some(Pooled { ref addr, .. }) = self.pool else { return Ok(()) };
        let Some(remote) = remote else { return Ok(()) };
        if let Some(shadow) = shadow_buildx_config(&self.env, remote, addr)? {
            info!("using {BUILDX_CONFIG}={shadow}");
            self.buildx_config = Some(shadow);
        }
        Ok(())
    }

    pub(crate) async fn maybe_inspect_builder(&mut self) -> Result<()> {
        let Some(ref name) = self.builder.name else { return Ok(()) };
        let Some(Driver::DockerContainer) = self.builder.driver else { return Ok(()) };

        let mut cmd = self.cli()?;
        cmd.arg("inspect").arg(builder_container(name));

        let (succeeded, stdout, stderr) = cmd.exec().await?;
        if !succeeded {
            let stderr = String::from_utf8_lossy(&stderr);
            bail!("Failed to inspect {BUILDX_BUILDER}={name:?}'s container: maybe that builder was never started?
Try `docker buildx inspect --bootstrap {name}`
{stderr}")
        }

        let stdout = String::from_utf8_lossy(&stdout);
        let inspect: Vec<DockerInspect> = serde_json::from_str(&stdout)
            .map_err(|e| anyhow!("Failed decoding docker inspect: {e}"))?;
        if let Some(DockerInspect { id, mounts }) = inspect.into_iter().next()
            && !id.is_empty()
        {
            self.builder.id = Some(id);
            if let Some(InspectMount { source }) = mounts.into_iter().next() {
                self.builder.data = Some(source);
            }
        }

        Ok(())
    }

    pub(crate) async fn maybe_setup_builder(
        &mut self,
        env: Option<&str>,
        remote: Option<&RemoteDaemon>,
        reserve: Option<u64>,
    ) -> Result<()> {
        if self.runner == Runner::Podman {
            return self.maybe_setup_podman(env, reserve).await;
        }
        // Without buildx, buildctl's builder is the buildkitd at $BUILDKIT_HOST: none to set up
        if !self.has_builders() {
            info!("Skipping builder setup (runner:{})", self.runner);
            return Ok(());
        }

        let ours = self.managed(remote);
        let (managed, name) = match env {
            None | Some(MANAGED) => (true, ours.name.as_str()),
            Some("") => {
                if let Some(ref img) = self.builder.image {
                    bail!("Not using a builder, however {CARGOGREEN_BUILDER_IMAGE}={img:?} is set")
                }
                return self.maybe_shadow_buildx_config(remote);
            }
            Some(name) => (false, name),
        };
        if !managed {
            self.maybe_shadow_buildx_config(remote)?; // Before listing: shows the pooled endpoints
        }

        let builders = self.list_builders().await?;
        let builder = find_builder(name, &builders);
        info!("found builder {builder:?}");
        // Owned: kept along creating it, which changes `self`
        let pooled = self.pool.as_ref().map(|Pooled { var, .. }| var.clone());
        let pooled = pooled.as_deref();
        let proxies = self.builder_proxies(&ours, remote);
        let image = self.builder.image.clone();
        let wanted = Wanted { name, managed, ours: &ours, image: image.as_ref(), reserve, proxies };
        let reserved = builder.and_then(BuildxBuilder::gc_policy).map(|rule| rule.reserved_space);
        let keeping = keeping(reserve, reserved);
        let (chosen, advice) = wanted.setup(builder, pooled)?;
        for msg in advice {
            eprintln!("{msg}");
        }
        let (proxies, made) = (&wanted.proxies, Some((&wanted, pooled)));
        match chosen {
            Setup::Use => {}
            Setup::Create => {
                let prepared = self.prepare_builder(name, &ours, proxies, keeping).await?;
                self.create_builder_as(prepared, made).await?;
            }
            Setup::Recreate => {
                let prepared = self.prepare_builder(name, &ours, proxies, keeping).await?;
                self.remove_builder(name, true).await?;
                self.create_builder_as(prepared, made).await?;
            }
            Setup::Grow => {
                let prepared = match self.prepare_builder(name, &ours, proxies, keeping).await {
                    Ok(prepared) => self.try_removing_builder(name, true).await.map(|()| prepared),
                    Err(e) => Err(e),
                };
                match prepared {
                    Ok(prepared) => self.create_builder_as(prepared, made).await?,
                    // Not worth losing the cache over
                    Err(e) => warn!("not growing builder {name:?}: {e}"),
                }
            }
        }

        if self.builder.image.is_none() {
            // Only informational: only used through showing envs values
            self.builder.image = builder.and_then(BuildxBuilder::first_image);
        }
        self.builder.driver =
            if managed { Some(ours.driver) } else { builder.map(|bb| bb.driver.clone()) };
        if self.runner.is_buildctl() && self.builder.driver != Some(Driver::DockerContainer) {
            // buildctl reaches a builder's daemon through its container
            let driver = self.builder.driver.as_ref().map(ToString::to_string).unwrap_or_default();
            bail!(
                "{CARGOGREEN_RUNNER}={} builds on docker-container builders only, yet {BUILDX_BUILDER}={name:?} is {driver}",
                self.runner
            )
        }
        self.builder.name = Some(name.to_owned());
        Ok(())
    }

    /// Warns when the builder's cache is about to be cleaned. Quiet about failing to tell.
    pub(crate) async fn warn_if_nearly_full(&self) {
        let Some(ref name) = self.builder.name else { return };
        let Some(Driver::DockerContainer) = self.builder.driver else { return };
        let used = async {
            let mut cmd = self.cli()?;
            cmd.args(["buildx", "du", "--builder", name]);
            let (true, stdout, _) = cmd.exec().await? else { bail!("Failed `buildx du`") };
            total_du(&String::from_utf8_lossy(&stdout)).ok_or_else(|| anyhow!("No total"))
        };
        let (used, builders) = match (used.await, self.list_builders().await) {
            (Ok(used), Ok(builders)) => (used, builders),
            (used, builders) => {
                info!("not checking builder limits: {:?} {:?}", used.err(), builders.err());
                return;
            }
        };
        let Some(rule) = find_builder(name, &builders).and_then(BuildxBuilder::gc_policy) else {
            return;
        };
        // Only seen for builders keeping their data on this host
        let free = self.builder.data.as_deref().and_then(|data| fs().free_space(data).ok());
        if let Some(warning) = rule.nearly_full(used, free) {
            eprintln!("{warning}");
        }
    }

    pub(crate) async fn remove_builder(&mut self, name: &str, keep_state: bool) -> Result<()> {
        if !keep_state {
            return self.try_removing_builder(name, false).await;
        }
        // First try keeping state...
        if self.try_removing_builder(name, true).await.is_err() {
            // ...then stop messing about.
            self.try_removing_builder(name, false).await?;
        }
        Ok(())
    }

    /// Same as what the managed builder gets created with: buildx has no way to clone a builder.
    pub(crate) async fn create_new_builder(
        &mut self,
        remote: Option<&RemoteDaemon>,
        reserve: Option<u64>,
    ) -> Result<()> {
        let ours = self.managed(remote);
        let name = new_builder_name(self.runner_env(BUILDX_BUILDER!()), &ours.name)?;
        if find_builder(&name, &self.list_builders().await?).is_some() {
            bail!("Builder {name:?} already exists")
        }
        let proxies = self.builder_proxies(&ours, remote);
        let prepared = self.prepare_builder(&name, &ours, &proxies, reserve).await?;
        self.create_builder(prepared).await
    }

    /// All that creating a builder needs (notably from the network). To call before removing the
    /// builder it replaces: should this fail, that one's still there.
    pub(crate) async fn prepare_builder(
        &self,
        name: &str,
        ours: &Managed,
        proxies: &Proxies,
        reserve: Option<u64>,
    ) -> Result<Prepared> {
        if let Some(args) = ours.remote_args(name) {
            if let Some(ref img) = self.builder.image {
                bail!("{CARGOGREEN_BUILDER_IMAGE}={img:?} cannot apply to {BUILDKIT_HOST}'s daemon")
            }
            return Ok(Prepared { args, cfg: None, img: None });
        }

        let Daemon { cfg, host_network, img } = self.prepare_daemon(reserve).await?;
        let args = container_args(name, cfg.as_deref(), host_network, &img, proxies);
        self.ensure_pulled(&img).await?;
        Ok(Prepared { args, cfg, img: Some(img) })
    }

    /// What a buildkitd of ours runs with. Its config gets written to a temporary file.
    pub(crate) async fn prepare_daemon(&self, reserve: Option<u64>) -> Result<Daemon> {
        // An IndexSet, not a BTreeSet: inherited ordering
        let hosts: IndexSet<_> = self
            .cache
            .from_images
            .iter()
            .chain(self.cache.to_images.iter())
            .chain(self.cache.images.iter())
            .map(ImageUri::host)
            .collect();

        let mut clt = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(4))
            .build()
            .map_err(|e| anyhow!("Cannot create HTTP(s) client: {e}"))?;

        async fn tst(clt: &mut reqwest::Client, scheme: &'static str, domain: &str) -> Result<()> {
            let req = clt.get(format!("{scheme}://{domain}/v2/_catalog")).build()?;
            let _ = clt.execute(req).await?.text().await?;
            Ok(())
        }

        let mut http_only = vec![];
        for domain in &hosts {
            if tst(&mut clt, "https", domain).await.is_err()
                && tst(&mut clt, "http", domain).await.is_ok()
            {
                http_only.push(*domain);
            }
        }

        let mut config =
            buildkitd_config(&self.registry_mirrors, http_only, upstream_nameservers());
        if let Some(reserve) = reserve {
            reserving(&mut config, reserve);
        }
        let cfg = if config != buildkitd::Config::default() {
            let config = toml::to_string_pretty(&config)
                .map_err(|e| anyhow!("Cannot serialize {config:?}: {e}"))?;
            let cfg = tmp().join(format!("{:#x}.toml", crc32fast::hash(config.as_bytes())));
            fs().write(&cfg, &config)
                .map_err(|e| anyhow!("Failed writing buildkitd {cfg}: {e}"))?;
            Some(cfg)
        } else {
            None
        };

        let img = if let Some(ref img) = self.builder.image {
            img.clone()
        } else {
            fetch_digest(&self.runner, &BUILDKIT_IMAGE).await?
        };

        let host_network = hosts.iter().any(|domain| is_local(domain));
        Ok(Daemon { cfg, host_network, img })
    }

    /// Creating a builder pulls its image, or uses the one we have should that fail
    pub(crate) async fn ensure_pulled(&self, img: &ImageUri) -> Result<()> {
        let img = img.noscheme();
        let mut cmd = self.cli()?;
        cmd.args(["image", "inspect", img]);
        if cmd.exec().await?.0 {
            return Ok(());
        }
        let mut retrier = Retrier::with_max_attempts(5);
        loop {
            let mut cmd = self.cli()?;
            cmd.args(["pull", img]);
            let (succeeded, _, stderr) = cmd.exec().await?;
            if succeeded {
                return Ok(());
            }
            let stderr = String::from_utf8_lossy(&stderr);
            if let Some(again) = transient(stderr.lines())
                && retrier.continues()
            {
                retrier.backoff("pull", again).await;
                continue;
            }
            bail!("Failed pulling builder image {img}: {stderr}")
        }
    }

    pub(crate) async fn create_builder(&mut self, prepared: Prepared) -> Result<()> {
        self.create_builder_as(prepared, None).await
    }

    /// Creates the builder `prepared` is for. Given what is `wanted` of it, a builder of that name
    /// created meanwhile (eg. by a concurrent `cargo green`) does as well, should it match.
    async fn create_builder_as(
        &mut self,
        prepared: Prepared,
        wanted: Option<(&Wanted<'_>, Option<&str>)>,
    ) -> Result<()> {
        let Prepared { args, cfg, img } = prepared;
        self.create_builder_with(args, wanted).await?;

        if let Some(cfg) = cfg {
            let _ = fs()
                .remove_file(&cfg)
                .map_err(|e| anyhow!("Failed cleaning up buildkitd config: {e}"));
        }

        if img.is_some() {
            self.builder.image = img;
        }
        Ok(())
    }

    async fn create_builder_with(
        &self,
        args: impl IntoIterator<Item: AsRef<OsStr>>,
        wanted: Option<(&Wanted<'_>, Option<&str>)>,
    ) -> Result<()> {
        fn exists(stderr: &str) -> bool {
            stderr.contains("existing instance") && stderr.contains("but no append mode")
        }
        fn builder_transient_error(stderr: &str) -> Result<anyhow::Error> {
            if exists(stderr) {
                return Ok(anyhow!("A builder with the same name already exists..."));
            }
            if stderr.contains(" context deadline exceeded ") {
                return Ok(anyhow!("Network connection mishap..."));
            }
            bail!("Failed to create builder: {stderr}")
        }

        // Reused across attempts
        let args: Vec<_> = args.into_iter().collect();
        let mut retrier = Retrier::with_max_attempts(5);
        loop {
            assert!(!self.runner.is_none(), "create_builder() called with Runner::None");
            let mut cmd = self.cli()?;
            cmd.args(&args);
            let (succeeded, _, stderr) = cmd.exec().await?;
            if succeeded {
                break;
            }
            let stderr = String::from_utf8_lossy(&stderr);
            if exists(&stderr)
                && let Some((wanted, pooled)) = wanted
                && self.existing_is(wanted, pooled).await?
            {
                info!("builder {:?} got created meanwhile, as wanted", wanted.name);
                break;
            }
            if retrier.continues() {
                retrier.backoff("build", builder_transient_error(&stderr)?).await;
                continue;
            }
            bail!(
                "Could not create builder after {} attempts. Is {} OK?\n{stderr}",
                retrier.max(),
                self.runner
            )
        }

        Ok(())
    }

    /// Whether the existing builder of that name is as `wanted`, once it has started: another
    /// process may be creating it at the same time.
    async fn existing_is(
        &self,
        wanted @ Wanted { name, .. }: &Wanted<'_>,
        pooled: Option<&str>,
    ) -> Result<bool> {
        let mut cmd = self.cli()?;
        cmd.args(["buildx", "inspect", "--bootstrap", name]);
        let (started, _, stderr) = cmd.exec().await?;
        if !started {
            info!("builder {name:?} did not start: {}", String::from_utf8_lossy(&stderr));
            return Ok(false);
        }
        let builders = self.list_builders().await?;
        let (chosen, _) = wanted.setup(find_builder(name, &builders), pooled)?;
        Ok(chosen == Setup::Use)
    }

    async fn try_removing_builder(&self, name: &str, keep_state: bool) -> Result<()> {
        assert!(!self.runner.is_none(), "try_removing_builder() called with Runner::None");
        let mut cmd = self.cli()?;
        cmd.args(["buildx", "rm", "--builder", name]);
        if keep_state {
            cmd.arg("--keep-state");
        } else {
            cmd.arg("--force");
        }

        let (succeeded, _, stderr) = cmd.exec().await?;
        if !succeeded {
            let stderr = String::from_utf8_lossy(&stderr);
            if stderr.contains(&format!("no builder {name:?} found")) {
                return Ok(());
            }
            bail!("Failed to remove builder {name:?}: {stderr}")
        }
        Ok(())
    }

    /// Names of all the builders we manage, whichever daemon they are for
    pub(crate) async fn our_builders(&self) -> Result<Vec<String>> {
        let names = self.list_builders().await?.into_iter().map(|builder| builder.name);
        Ok(names.filter(|name| name.starts_with(MANAGED)).collect())
    }

    async fn list_builders(&self) -> Result<Vec<BuildxBuilder>> {
        assert!(!self.runner.is_none(), "list_builders() called with Runner::None");
        let mut cmd = self.cli()?;
        cmd.args(["buildx", "ls", "--format=json"]);
        let (succeeded, stdout, stderr) = cmd.exec().await?;
        let stdout = String::from_utf8_lossy(&stdout);
        if !succeeded {
            let stderr = String::from_utf8_lossy(&stderr);
            // Stacking STDIOs as I have no clue how this can fail
            bail!("Failed listing builders: {stderr}{stdout}")
        }
        parse_builders(&stdout)
    }
}

/// What to do about the builder builds use
#[derive(Debug, PartialEq, Eq)]
enum Setup {
    Use,
    Create,
    Recreate,
    Grow,
}

/// The builder builds should use
struct Wanted<'a> {
    name: &'a str,
    /// Whether we manage it, as opposed to the user
    managed: bool,
    ours: &'a Managed,
    image: Option<&'a ImageUri>,
    /// What its cache is to reserve for this project, if more than by default
    reserve: Option<u64>,
    /// What our builder's daemon is to run with, see [`Green::builder_proxies`]
    proxies: Proxies,
}

impl Wanted<'_> {
    /// Decides what to do, given the `existing` builder of that name.
    /// Also gives advice to show.
    fn setup(
        &self,
        existing: Option<&BuildxBuilder>,
        pooled: Option<&str>,
    ) -> Result<(Setup, Vec<String>)> {
        let Self { name, managed, ours, image, reserve, ref proxies } = *self;
        let Some(existing) = existing else {
            if !managed {
                bail!("{BUILDX_BUILDER}={name} does not exist")
            }
            return Ok((Setup::Create, vec![]));
        };

        let (mut recreate, mut advice) = (false, vec![]);

        if let Some(ref endpoint) = ours.endpoint
            && !existing.uses_endpoint(endpoint)
        {
            if managed {
                recreate = true;
            } else if let Some(var) = pooled {
                advice.push(format!(
                    "Existing {BUILDX_BUILDER}={name:?} does not use ${var}'s address (names are not resolved): its connections are not pooled"
                ));
            }
        }

        if let Some(img) = image
            && !existing.uses_image(img)
        {
            if !managed {
                bail!(
                    "Existing {BUILDX_BUILDER}={name:?} does not match {CARGOGREEN_BUILDER_IMAGE}={img:?}"
                )
            }
            recreate = true;
        }

        // Its daemon only reads them when it starts: re-created, keeping its content
        if managed && ours.driver == Driver::DockerContainer && existing.proxies() != *proxies {
            recreate = true;
        }

        if !existing.uses_version_newer_or_equal_to(&LATEST_BUILDKIT) {
            // Exluding "remote": no way to upgrade version there
            if managed && ours.driver != Driver::Remote {
                recreate = true;
            } else {
                advice.push(format!(
                    "
Existing {BUILDX_BUILDER}={name:?} runs a BuildKit version older than v{latest}
Maybe try to remove and re-create your builder with:
    docker buildx rm {name} --keep-state
then run your cargo command again.
",
                    latest = LATEST_BUILDKIT.as_str(),
                ));
            }
        }

        let mut grow = false;
        if let Some(reserve) = reserve
            && let Some(GcPolicy { reserved_space, .. }) = existing.gc_policy()
            && reserved_space < reserve
        {
            if managed && ours.driver == Driver::DockerContainer {
                grow = true;
                advice.push(format!(
                    "Growing builder {name:?}'s cache for this project, keeping its content"
                ));
            } else {
                advice.push(format!(
                    "{BUILDX_BUILDER}={name:?} reserves {has}GB for its cache, this project may need {wants}GB",
                    has = reserved_space / 1_000_000_000,
                    wants = reserve / 1_000_000_000,
                ));
            }
        }

        let setup = match (recreate, grow) {
            (true, _) => Setup::Recreate,
            (false, true) => Setup::Grow,
            (false, false) => Setup::Use,
        };
        Ok((setup, advice))
    }
}

impl Managed {
    /// `docker buildx create` arguments for builder `name`, when it is our `remote` builder
    fn remote_args(&self, desired: &str) -> Option<Vec<String>> {
        let Self { name, driver: Driver::Remote, endpoint: Some(endpoint), tls } = self else {
            return None;
        };
        if name != desired {
            return None;
        }
        let mut args = vec!["buildx".to_owned(), "create".to_owned(), "--bootstrap".to_owned()];
        args.extend(["--name".to_owned(), name.to_owned()]);
        args.extend(["--driver".to_owned(), Driver::Remote.to_string()]);
        // Not pooled (the pool would handle TLS): let buildx do it
        if let Some(TlsFiles { ca, cert_key }) = tls {
            let mut opts = format!("cacert={ca}");
            if let Some((cert, key)) = cert_key {
                opts.push_str(&format!(",cert={cert},key={key}"));
            }
            args.extend(["--driver-opt".to_owned(), opts]);
        }
        args.push(endpoint.to_string());
        Some(args)
    }
}

/// The container buildx runs a `docker-container` builder's daemon in (its first and only node)
#[must_use]
pub(crate) fn builder_container(name: &str) -> String {
    format!("buildx_buildkit_{name}0")
}

/// The builder `$BUILDX_BUILDER` asks to create: same meanings as when picking one to build on
fn new_builder_name(env: Option<&str>, managed: &str) -> Result<String> {
    match env {
        None | Some(MANAGED) => Ok(managed.to_owned()),
        Some("") => bail!("{BUILDX_BUILDER} is empty: no builder to create"),
        Some(name) => Ok(name.to_owned()),
    }
}

#[test]
fn new_builder_names() {
    const OURS: &str = "supergreen-ssh___host";
    assert_eq!(new_builder_name(None, OURS).unwrap(), OURS);
    assert_eq!(new_builder_name(Some(MANAGED), OURS).unwrap(), OURS);
    assert!(new_builder_name(Some(""), OURS).is_err());
    assert_eq!(new_builder_name(Some("mine"), OURS).unwrap(), "mine");
}

/// `docker buildx create` arguments for a `docker-container` builder
///
/// Its daemon's environment gets the `proxies`.
#[must_use]
fn container_args(
    name: &str,
    cfg: Option<&Utf8Path>,
    host_network: bool,
    img: &ImageUri,
    proxies: &Proxies,
) -> Vec<String> {
    let mut args = vec!["buildx".to_owned(), "create".to_owned(), "--bootstrap".to_owned()];
    args.extend(["--name".to_owned(), name.to_owned()]);
    args.extend(["--driver".to_owned(), Driver::DockerContainer.to_string()]);
    if let Some(cfg) = cfg {
        args.extend(["--buildkitd-config".to_owned(), cfg.to_string()]);
    }
    if host_network {
        // From [Insecure Entitlement "network.host" not working](https://github.com/docker/buildx/issues/835)
        args.extend([
            "--driver-opt=network=host".to_owned(),
            "--buildkitd-flags".to_owned(),
            "--allow-insecure-entitlement=network.host".to_owned(),
        ]);
    }
    args.extend(proxies.driver_opts());
    args.push(format!("--driver-opt=image={}", img.noscheme()));
    args
}

/// BuildKit's configuration: docker.io `mirrors`, registries only reachable over `http://`
/// and resolvers for RUN steps.
#[must_use]
fn buildkitd_config<'a>(
    mirrors: &[String],
    http_only: impl IntoIterator<Item = &'a str>,
    nameservers: Vec<String>,
) -> buildkitd::Config {
    let mut config = buildkitd::Config::default();
    if !nameservers.is_empty() {
        config.dns = Some(buildkitd::Dns { nameservers });
    }
    if !mirrors.is_empty() {
        config.set_registry_mirrors("docker.io", mirrors.to_vec());
    }
    for domain in http_only {
        let http = buildkitd::Registry { http: true, ..Default::default() };
        config.registry.insert(domain.to_owned(), http);
    }
    config
}

/// A `docker-container` builder runs on the host's network (by default, and with `network=host`)
/// so it copies this host's `/etc/resolv.conf`. Under systemd-resolved that only
/// lists its loopback stub (127.0.0.53), which RUN steps cannot reach: BuildKit then falls back to
/// public resolvers (8.8.8.8, ...) that some networks block. So hand it the actual upstream resolvers,
/// as Docker Engine does for its containers.
///
/// They are those of the network this host is on when the builder gets created.
#[must_use]
fn upstream_nameservers() -> Vec<String> {
    const RESOLVED: &str = "/run/systemd/resolve/resolv.conf";
    let Ok(txt) = fs().read_to_string(RESOLVED.into()) else { return vec![] };
    let mut nameservers = nameservers(&txt);
    info!("using {RESOLVED}'s nameservers for RUN steps: {nameservers:?}");
    nameservers.sort();
    nameservers
}

/// Non-loopback `nameserver` entries of a `resolv.conf`
#[must_use]
fn nameservers(resolv_conf: &str) -> Vec<String> {
    resolv_conf
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            (words.next() == Some("nameserver")).then(|| words.next()).flatten()
        })
        .filter(|ns| ns.parse::<std::net::IpAddr>().is_ok_and(|ip| !ip.is_loopback()))
        .map(ToOwned::to_owned)
        .collect()
}

/// Whether a registry runs on this machine: its host is `localhost` or a loopback IP
#[must_use]
fn is_local(domain: &str) -> bool {
    let Ok(url) = Url::parse(&format!("http://{domain}")) else { return false };
    match url.host() {
        Some(Host::Domain(domain)) => domain == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

#[cfg(test)]
mod setup {
    use anyhow::Result;
    use url::Url;

    use super::{
        BuilderNode, BuildxBuilder, Driver, DriverOpts, MANAGED, Managed, Proxies, Setup, Wanted,
        buildkitd_config, container_args, is_local, nameservers, parse_builders,
    };
    use crate::{
        buildkitd,
        green::Green,
        image_uri::ImageUri,
        redact::Vars,
        remote::{Pooled, RemoteDaemon, TlsFiles},
    };

    fn url(addr: &str) -> Url {
        Url::parse(addr).unwrap()
    }

    fn img(uri: &str) -> ImageUri {
        ImageUri::try_new(uri).unwrap()
    }

    fn remote(endpoint: &str, tls: Option<TlsFiles>) -> Managed {
        let (name, driver) = ("supergreen-buildkit-h".to_owned(), Driver::Remote);
        Managed { name, driver, endpoint: Some(url(endpoint)), tls }
    }

    fn existing(endpoint: &str, version: &str, image: Option<&str>) -> BuildxBuilder {
        BuildxBuilder {
            name: "b".to_owned(),
            driver: Driver::DockerContainer,
            nodes: vec![BuilderNode {
                version: Some(version.to_owned()),
                endpoint: Some(endpoint.to_owned()),
                gc_policy: None,
                driver_opts: image
                    .map(|i| DriverOpts { image: Some(i.to_owned()), others: Vars::default() }),
            }],
        }
    }

    const NEW: &str = "v99.0.0";
    const OLD: &str = "v0.1.0";

    fn docker_on(endpoint: &str) -> Managed {
        Managed { endpoint: Some(url(endpoint)), ..Managed::default() }
    }

    fn setup(
        managed: bool,
        ours: &Managed,
        image: Option<&ImageUri>,
        existing: Option<&BuildxBuilder>,
        pooled: Option<&str>,
    ) -> Result<(Setup, Vec<String>)> {
        let proxies = Proxies::default();
        Wanted { name: "b", managed, ours, image, reserve: None, proxies }.setup(existing, pooled)
    }

    #[test]
    fn driver_names() {
        for (driver, name) in [
            (Driver::Docker, "docker"),
            (Driver::DockerContainer, "docker-container"),
            (Driver::Remote, "remote"),
            (Driver::Other("kubernetes".to_owned()), "kubernetes"),
        ] {
            assert_eq!(driver.to_string(), name);
            assert_eq!(name.parse::<Driver>().unwrap(), driver);
            assert_eq!(serde_json::to_string(&driver).unwrap(), format!("{name:?}"));
        }
    }

    #[test]
    fn create_missing_managed() {
        let (chosen, advice) = setup(true, &Managed::default(), None, None, None).unwrap();
        assert_eq!((chosen, advice), (Setup::Create, vec![]));
    }

    #[test]
    fn missing_unmanaged() {
        assert!(setup(false, &Managed::default(), None, None, None).is_err());
    }

    #[test]
    fn use_up_to_date() {
        let ours = docker_on("ssh://h");
        let existing = existing("ssh://h", NEW, None);
        let (chosen, advice) = setup(true, &ours, None, Some(&existing), None).unwrap();
        assert_eq!((chosen, advice.len()), (Setup::Use, 0));
    }

    #[test]
    fn recreate_managed_on_other_endpoint() {
        let ours = docker_on("ssh://h");
        let existing = existing("ssh://g", NEW, None);
        let (chosen, advice) = setup(true, &ours, None, Some(&existing), None).unwrap();
        assert_eq!((chosen, advice.len()), (Setup::Recreate, 0));
    }

    #[test]
    fn unmanaged_on_other_endpoint() {
        let ours = docker_on("unix:///pool.sock");
        let bb = existing("ssh://h", NEW, None);
        assert_eq!(setup(false, &ours, None, Some(&bb), None).unwrap(), (Setup::Use, vec![]));
        let (chosen, advice) = setup(false, &ours, None, Some(&bb), Some(DOCKER_HOST!())).unwrap();
        assert_eq!((chosen, advice.len()), (Setup::Use, 1));
    }

    #[test]
    fn image_mismatch() {
        // Builder images are locked
        let image = img("docker-image://docker.io/moby/buildkit:latest")
            .lock(&format!("sha256:{}", "0".repeat(64)));
        let bb = existing("ssh://h", NEW, Some("docker.io/moby/buildkit:old"));
        let ours = docker_on("ssh://h");
        let (chosen, advice) = setup(true, &ours, Some(&image), Some(&bb), None).unwrap();
        assert_eq!((chosen, advice.len()), (Setup::Recreate, 0));
        assert!(setup(false, &ours, Some(&image), Some(&bb), None).is_err());

        let bb = existing("ssh://h", NEW, Some("docker.io/moby/buildkit:latest"));
        let (chosen, advice) = setup(false, &ours, Some(&image), Some(&bb), None).unwrap();
        assert_eq!((chosen, advice), (Setup::Use, vec![]));
    }

    #[test]
    fn old_versions() {
        let bb = existing("ssh://h", OLD, None);
        let (chosen, advice) = setup(true, &docker_on("ssh://h"), None, Some(&bb), None).unwrap();
        assert_eq!((chosen, advice), (Setup::Recreate, vec![]));

        // Cannot upgrade a remote daemon nor others' builders: advise
        for (managed, ours) in [(true, remote("ssh://h", None)), (false, docker_on("ssh://h"))] {
            let (chosen, advice) = setup(managed, &ours, None, Some(&bb), None).unwrap();
            assert_eq!((chosen, advice.len()), (Setup::Use, 1));
        }
    }

    #[test]
    fn remote_args_plain() {
        let args = remote("ssh://h", None).remote_args("supergreen-buildkit-h").unwrap();
        assert_eq!(
            args.join(" "),
            "buildx create --bootstrap --name supergreen-buildkit-h --driver remote ssh://h"
        );
    }

    #[test]
    fn remote_args_tls() {
        let cert_key = Some(("/c/cert.pem".into(), "/c/key.pem".into()));
        let tls = TlsFiles { ca: "/c/ca.pem".into(), cert_key };
        let args = remote("tcp://h:1234", Some(tls)).remote_args("supergreen-buildkit-h").unwrap();
        assert_eq!(
            args.join(" "),
            "buildx create --bootstrap --name supergreen-buildkit-h --driver remote \
             --driver-opt cacert=/c/ca.pem,cert=/c/cert.pem,key=/c/key.pem \
             tcp://h:1234"
        );
    }

    #[test]
    fn remote_args_only_for_our_remote_builder() {
        assert_eq!(remote("ssh://h", None).remote_args("other"), None);
        assert_eq!(Managed::default().remote_args(MANAGED), None);
    }

    #[test]
    fn container_args_minimal() {
        let image = img("docker-image://docker.io/moby/buildkit:latest");
        assert_eq!(
            container_args("b", None, false, &image, &Proxies::default()).join(" "),
            "buildx create --bootstrap --name b --driver docker-container \
             --driver-opt=image=docker.io/moby/buildkit:latest"
        );
    }

    #[test]
    fn container_args_all() {
        let image = img("docker-image://docker.io/moby/buildkit:latest");
        let env = Vars::from([
            (HTTPS_PROXY!(), "http://p:3128"),
            (NO_PROXY!(), "localhost,.corp"),
            (http_proxy!(), ""),
            ("PATH", "/bin"),
        ]);
        assert_eq!(
            container_args("b", Some("/tmp/x.toml".into()), true, &image, &Proxies::from_env(&env))
                .join(" "),
            "buildx create --bootstrap --name b --driver docker-container \
             --buildkitd-config /tmp/x.toml \
             --driver-opt=network=host \
             --buildkitd-flags --allow-insecure-entitlement=network.host \
             --driver-opt=env.HTTPS_PROXY=http://p:3128 \
             --driver-opt=\"env.NO_PROXY=localhost,.corp\" \
             --driver-opt=image=docker.io/moby/buildkit:latest"
        );
    }

    #[test_case::test_case("unix:///var/run/docker.sock", true; "default socket")]
    #[test_case::test_case("unix:///run/user/1000/docker.sock", true; "rootless socket")]
    #[test_case::test_case("ssh://me@h", false; "ssh")]
    #[test_case::test_case("tcp://h:2376", false; "tcp")]
    fn only_local_daemons_get_proxies(addr: &str, local: bool) {
        let env = Vars::from([(DOCKER_HOST!(), addr), (HTTPS_PROXY!(), "http://p:3128")]);
        let remote = RemoteDaemon::from_env(&env).unwrap();
        let expected = if local { Proxies::from_env(&env) } else { Proxies::default() };
        let mut green = Green { env, ..Default::default() };
        let ours = green.managed(remote.as_ref());
        assert_eq!(green.builder_proxies(&ours, remote.as_ref()), expected);

        // Through our pool, whose socket is always a local one
        let pool = Url::parse("unix:///run/user/1000/cargo-green/pool-x.sock").unwrap();
        green.pool = Some(Pooled { var: DOCKER_HOST!().to_owned(), addr: pool });
        let ours = green.managed(remote.as_ref());
        assert_eq!(green.builder_proxies(&ours, remote.as_ref()), expected);
    }

    /// As `docker buildx ls --format=json` shows a builder created with proxy settings
    #[test]
    fn proxy_settings_changed() {
        let json = r#"{"Driver":"docker-container","Name":"b","Nodes":[{"DriverOpts":{"env.NO_PROXY":"a,b","env.http_proxy":"http://me:hunter2@x:1","image":"moby/buildkit"},"Endpoint":"unix:///var/run/docker.sock","Version":"v99.0.0"}]}"#;
        let bb = &parse_builders(json).unwrap()[0];
        let same = Vars::from([(NO_PROXY!(), "a,b"), (http_proxy!(), "http://me:hunter2@x:1")]);
        assert_eq!(bb.proxies(), Proxies::from_env(&same));
        assert!(!format!("{bb:?} {:?}", bb.proxies()).contains("hunter2"));

        let ours = Managed::default();
        for (env, expected) in [
            (same, Setup::Use),
            (Vars::from([(NO_PROXY!(), "a,b")]), Setup::Recreate),
            (Vars::from([]), Setup::Recreate),
        ] {
            let proxies = Proxies::from_env(&env);
            let wanted = Wanted {
                name: "b",
                managed: true,
                ours: &ours,
                image: None,
                reserve: None,
                proxies,
            };
            assert_eq!(wanted.setup(Some(bb), None).unwrap().0, expected, "{env:?}");
            // Not ours: left as is
            let wanted = Wanted { managed: false, ..wanted };
            assert_eq!(wanted.setup(Some(bb), None).unwrap().0, Setup::Use, "{env:?}");
        }
    }

    #[test]
    fn buildkitd_configs() {
        assert_eq!(buildkitd_config(&[], [], vec![]), buildkitd::Config::default());

        let config = buildkitd_config(
            &["mirror.gcr.io".to_owned()],
            ["localhost:5000"],
            vec!["10.9.0.2".to_owned()],
        );
        assert_eq!(config.registry["docker.io"].mirrors, ["mirror.gcr.io"]);
        assert!(config.registry["localhost:5000"].http);
        assert_eq!(config.dns.unwrap().nameservers, ["10.9.0.2"]);
    }

    #[test]
    fn upstream_nameservers_only() {
        let resolved =
            "# This is /run/systemd/resolve/resolv.conf managed by man:systemd-resolved(8).
nameserver 10.9.0.2
nameserver 127.0.0.53
nameserver  2001:db8::1
nameserver fe80::1%wlan0
#nameserver 1.1.1.1
search home
";
        assert_eq!(nameservers(resolved), ["10.9.0.2", "2001:db8::1"]);
        assert!(nameservers("nameserver 127.0.0.53\noptions edns0\n").is_empty());
    }

    #[test]
    fn local_registries() {
        assert!(is_local("localhost:5000"));
        assert!(is_local("127.0.0.1:5000"));
        assert!(is_local("127.0.0.2"));
        assert!(is_local("[::1]:5000"));
        assert!(!is_local("localhost.example.com"));
        assert!(!is_local("127.0.0.1.nip.io"));
        assert!(!is_local("::1"));
        assert!(!is_local("ghcr.io"));
    }
}

#[inline]
fn parse_builders(json: &str) -> Result<Vec<BuildxBuilder>> {
    json.lines()
        .map(|line| serde_json::from_str::<BuildxBuilder>(line).map_err(Into::into))
        .collect::<Result<Vec<_>>>()
        .map_err(|e| anyhow!("Failed to decode builders list: {e}\n{json}"))
}

#[inline]
#[must_use]
fn find_builder<'a>(name: &str, builders: &'a [BuildxBuilder]) -> Option<&'a BuildxBuilder> {
    builders.iter().find(|b| b.name == name)
}

#[test]
fn find_builders() {
    let json_bla = include_str!("../fixtures/buildx_ls_bla.json");
    let mut builders_bla = parse_builders(json_bla.trim()).unwrap();
    // Garbage collection rules get read too, the fixtures' being long
    for node in builders_bla.iter_mut().flat_map(|builder| &mut builder.nodes) {
        let rules = node.gc_policy.take();
        assert!(rules.is_none_or(|rules| {
            rules.iter().any(|rule| rule.all && rule.max_used_space + rule.reserved_space > 0)
        }));
    }
    assert_eq!(find_builder("beepboop", &builders_bla), None);
    assert_eq!(
        find_builder("bla", &builders_bla).unwrap(),
        &BuildxBuilder {
            name: "bla".to_owned(),
            driver: Driver::DockerContainer,
            nodes: vec![BuilderNode {
                version: Some("v0.22.0".to_owned()),
                endpoint: Some("unix:///var/run/docker.sock".to_owned()),
                gc_policy: None,
                driver_opts: Some(DriverOpts {
                    image: Some("docker.io/moby/buildkit:buildx-stable-1".to_owned()),
                    others: Vars::default(),
                }),
            }],
        }
    );

    let json_default = include_str!("../fixtures/buildx_ls_default.json");
    let mut builders_default = parse_builders(json_default.trim()).unwrap();
    // Garbage collection rules get read too, the fixtures' being long
    for node in builders_default.iter_mut().flat_map(|builder| &mut builder.nodes) {
        let rules = node.gc_policy.take();
        assert!(rules.is_none_or(|rules| {
            rules.iter().any(|rule| rule.all && rule.max_used_space + rule.reserved_space > 0)
        }));
    }
    assert_eq!(
        find_builder("default", &builders_default).unwrap(),
        &BuildxBuilder {
            name: "default".to_owned(),
            driver: Driver::Docker,
            nodes: vec![BuilderNode {
                version: Some("v0.23.2".to_owned()),
                endpoint: Some("default".to_owned()),
                gc_policy: None,
                driver_opts: None,
            }],
        }
    );
}

#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
#[serde(rename_all = "PascalCase")]
struct BuilderNode {
    driver_opts: Option<DriverOpts>,
    endpoint: Option<String>,
    version: Option<String>,
    #[serde(rename = "GCPolicy")]
    gc_policy: Option<Vec<GcPolicy>>,
}

#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
struct DriverOpts {
    /// An ImageUri without `^docker-image://`
    image: Option<String>,
    /// E.g. `env.HTTP_PROXY`
    #[serde(flatten)]
    others: Vars,
}

/// <https://docs.docker.com/build/builders/drivers/>
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
#[serde(rename_all = "PascalCase")]
struct BuildxBuilder {
    name: String,
    driver: Driver,
    nodes: Vec<BuilderNode>,
}

impl BuildxBuilder {
    /// The rule of last resort of its garbage collection
    #[must_use]
    fn gc_policy(&self) -> Option<GcPolicy> {
        let rules = self.nodes.iter().filter_map(|node| node.gc_policy.as_ref()).flatten();
        rules.filter(|rule| rule.all).copied().max_by_key(|rule| rule.reserved_space)
    }

    /// The proxy settings its daemon runs with (its first node's)
    #[must_use]
    fn proxies(&self) -> Proxies {
        let opts = self.nodes.first().and_then(|node| node.driver_opts.as_ref());
        opts.map(|opts| Proxies::from_driver_opts(&opts.others)).unwrap_or_default()
    }

    fn uses_image(&self, img: &ImageUri) -> bool {
        self.nodes.iter().any(|BuilderNode { driver_opts, .. }| {
            driver_opts.iter().any(|DriverOpts { image, .. }| {
                if image.as_ref().is_some_and(|i| i.contains('@')) {
                    image.as_deref() == Some(img.noscheme())
                } else {
                    image.as_deref() == Some(img.unlocked().noscheme())
                }
            })
        })
    }

    fn uses_endpoint(&self, endpoint: &Url) -> bool {
        let endpoint = endpoint.as_str();
        self.nodes.iter().all(|BuilderNode { endpoint: ep, .. }| ep.as_deref() == Some(endpoint))
    }

    fn uses_version_newer_or_equal_to(&self, latest: &Version) -> bool {
        self.nodes.iter().any(|BuilderNode { version, .. }| {
            version.as_deref().is_some_and(|v| {
                let v = v.trim_start_matches('v');
                Version::from(v).is_some_and(|ref v| v >= latest)
            })
        })
    }

    fn first_image(&self) -> Option<ImageUri> {
        let mut imgs: Vec<_> = self
            .nodes
            .iter()
            .filter_map(|n| n.driver_opts.as_ref().map(|o| o.image.clone()))
            .flatten()
            .filter_map(|img| ImageUri::try_from(format!("docker-image://{img}")).ok())
            .collect();
        imgs.sort();
        imgs.dedup();
        imgs.first().cloned()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerInspect {
    id: String,
    mounts: Vec<InspectMount>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InspectMount {
    source: Utf8PathBuf,
}

#[cfg(test)]
mod room_to_grow {
    use super::{BuilderNode, BuildxBuilder, Driver, Managed, Proxies, Setup, Wanted};
    use crate::runner_limits::GcPolicy;

    const GB: u64 = 1_000_000_000;

    #[test_case::test_case(true, 10, Some(40), Setup::Grow; "managed and small")]
    #[test_case::test_case(true, 40, Some(40), Setup::Use; "big enough already")]
    #[test_case::test_case(true, 10, None, Setup::Use; "defaults are enough")]
    #[test_case::test_case(false, 10, Some(40), Setup::Use; "not ours to change")]
    fn only_a_too_small_managed_builder_grows(
        managed: bool,
        reserved: u64,
        reserve: Option<u64>,
        expected: Setup,
    ) {
        let rule = GcPolicy { all: true, reserved_space: reserved * GB, ..Default::default() };
        let existing = BuildxBuilder {
            name: "b".to_owned(),
            driver: Driver::DockerContainer,
            nodes: vec![BuilderNode {
                driver_opts: None,
                endpoint: None,
                version: Some("v99.0.0".to_owned()),
                gc_policy: Some(vec![rule]),
            }],
        };
        let ours = Managed::default();
        let wanted = Wanted {
            name: "b",
            managed,
            ours: &ours,
            image: None,
            reserve: reserve.map(|n| n * GB),
            proxies: Proxies::default(),
        };

        let (setup, advice) = wanted.setup(Some(&existing), None).unwrap();

        assert_eq!(setup, expected);
        assert_eq!(advice.is_empty(), managed && setup == Setup::Use, "{advice:?}");
    }
}

#[cfg(test)]
mod created_meanwhile {
    use std::{env, fs, os::unix::fs::PermissionsExt, process};

    use camino::Utf8PathBuf;
    use futures::future::join;
    use rustls::crypto::aws_lc_rs::default_provider;
    use tokio::runtime::Runtime;

    use super::{Managed, Proxies, Wanted};
    use crate::{
        green::Green,
        runner::FAKE_EXECUTABLE,
        sys::{
            Sys,
            fake::{FakeImages, images::DigestSource::Remote},
        },
    };

    const DIGEST: &str = "sha256:aaaa352fd5e1907ea2b934eb1023f217c5ae087992eb59fde121dce9c9ff21e0";

    /// A `docker` whose buildx keeps builders in `state`, and takes a while creating one: time for
    /// another process to find none and create it too. Starting one waits for its creation.
    ///
    /// Only one creation wins, through the shell's noclobber (`O_EXCL`): not `mkdir`, as uutils'
    /// (eg. Ubuntu 26.04's) lets two racing ones both succeed.
    fn fake_docker(state: &Utf8PathBuf) -> Utf8PathBuf {
        let script = format!(
            r#"#!/bin/sh
PATH=/usr/bin:/bin
state={state}
case "$1 $2" in
  'buildx ls') cat "$state"/*.json 2>/dev/null; exit 0 ;;
  'buildx create')
    while [ $# -gt 0 ]; do [ "$1" = --name ] && name=$2; shift; done
    sleep 1
    if ! (set -C; : >"$state/$name.lock") 2>/dev/null; then
      echo "ERROR: existing instance for \"$name\" but no append mode, specify the node name to make changes for existing instances" >&2
      exit 1
    fi
    echo "$name" >>"$state/created"
    printf '{{"Driver":"docker-container","Name":"%s","Nodes":[{{"Endpoint":"unix:///var/run/docker.sock","Version":"v99.0.0"}}]}}\n' "$name" >"$state/$name.json"
    exit 0 ;;
  'buildx inspect')
    name=$4
    while [ ! -e "$state/$name.json" ]; do sleep 0.1; done
    exit 0 ;;
  'image inspect') exit 0 ;;
esac
echo "unexpected: $*" >&2
exit 2
"#
        );
        let docker = state.join("docker");
        fs::write(&docker, script).unwrap();
        fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
        docker
    }

    /// A fresh `state` for this test's fake `docker`, which it then runs.
    fn fake_state(test: &str) -> Utf8PathBuf {
        let state: Utf8PathBuf = env::temp_dir().try_into().unwrap();
        let state = state.join(format!("cargo-green-{test}-{}", process::id()));
        let _ = fs::remove_dir_all(&state);
        fs::create_dir_all(&state).unwrap();
        FAKE_EXECUTABLE.set(Some(Box::leak(Box::new(fake_docker(&state)))));
        state
    }

    fn runtime() -> Runtime {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
    }

    #[test]
    fn concurrent_setups_use_the_one_builder_created() {
        let state = fake_state("concurrent-setups");
        let images = FakeImages::with_sources([(Remote, DIGEST)]);
        let _guard = Sys::install(Sys { images, ..Sys::fake() });
        let _ = default_provider().install_default(); // As main does, for registries' HTTP client

        let (mut a, mut b) = (Green::default(), Green::default());
        let (a_set, b_set) = runtime().block_on(join(
            a.maybe_setup_builder(None, None, None),
            b.maybe_setup_builder(None, None, None),
        ));

        let created = fs::read_to_string(state.join("created")).unwrap();
        fs::remove_dir_all(&state).unwrap();
        a_set.unwrap();
        b_set.unwrap();
        assert_eq!(created.lines().count(), 1, "{created}");
        assert_eq!(a.builder.name, b.builder.name);
    }

    /// Only a builder as wanted is one to use: another gets created again.
    #[test_case::test_case("v99.0.0" => true; "as wanted")]
    #[test_case::test_case("v0.1.0" => false; "too old")]
    fn the_existing_builder_is_used_when_as_wanted(version: &str) -> bool {
        let state = fake_state(&format!("existing-{version}"));
        fs::write(
            state.join("b.json"),
            format!(
                r#"{{"Driver":"docker-container","Name":"b","Nodes":[{{"Version":"{version}"}}]}}"#
            ),
        )
        .unwrap();
        let _guard = Sys::install(Sys::fake());

        let ours = Managed::default();
        let wanted = Wanted {
            name: "b",
            managed: true,
            ours: &ours,
            image: None,
            reserve: None,
            proxies: Proxies::default(),
        };
        let is = runtime().block_on(Green::default().existing_is(&wanted, None)).unwrap();
        fs::remove_dir_all(&state).unwrap();
        is
    }
}
