//! Runner `podman` builds through `buildctl` too, with a `buildkitd` running in a podman container
//! of ours (`supergreen-buildkitd`, or the one `$BUILDX_BUILDER` names), reached with
//! `BUILDKIT_HOST=podman-container://<name>`: podman's own builds (Buildah's) aren't BuildKit's.
//!
//! The container gets created as `docker`'s managed builder does: same image, same daemon config.
//! Its state (BuildKit's cache) lives in a volume of the same name, kept when it gets recreated.

use anyhow::{Result, anyhow, bail};
use log::info;

use crate::{
    all_our_envs::{BUILDKIT_HOST, BUILDX_BUILDER, CARGOGREEN_BUILDER_IMAGE, CARGOGREEN_RUNNER},
    builder::Daemon,
    green::Green,
    sys::fs,
};

/// The container the managed `buildkitd` runs in
pub(crate) const MANAGED: &str = "supergreen-buildkitd";

/// Where BuildKit reads its config, in its image
const CONFIG: &str = "/etc/buildkit/buildkitd.toml";

impl Green {
    /// Starts the `buildkitd` builds use, creating its container if need be.
    /// `env` is `$BUILDX_BUILDER`: empty means no container (`buildctl`'s default daemon then).
    pub(crate) async fn maybe_setup_podman(
        &mut self,
        env: Option<&str>,
        reserve: Option<u64>,
    ) -> Result<()> {
        if let Some(host) = self.runner_env(BUILDKIT_HOST!()) {
            info!("Skipping builder setup: {BUILDKIT_HOST}={host:?} is the builder");
            return Ok(());
        }
        if !self.has_cli() {
            bail!("{CARGOGREEN_RUNNER}=podman needs podman (or {BUILDKIT_HOST} set)")
        }
        let (managed, name) = match env {
            None => (true, MANAGED),
            Some("") => {
                if let Some(ref img) = self.builder.image {
                    bail!("Not using a builder, however {CARGOGREEN_BUILDER_IMAGE}={img:?} is set")
                }
                return Ok(());
            }
            Some(name) => (name == MANAGED, name),
        };

        match self.podman_running(name).await? {
            Some(true) => {}
            Some(false) => self.podman(&["start", name]).await?,
            None if !managed => bail!("{BUILDX_BUILDER}={name:?}: no such podman container"),
            None => self.create_podman_builder(name, reserve).await?,
        }
        self.builder.name = Some(name.to_owned());
        Ok(())
    }

    /// Whether that container is running, if it exists
    async fn podman_running(&self, name: &str) -> Result<Option<bool>> {
        let mut cmd = self.cli()?;
        cmd.args(["container", "inspect", "--format={{.State.Running}}", name]);
        let (succeeded, stdout, _) = cmd.exec().await?;
        Ok(succeeded.then(|| String::from_utf8_lossy(&stdout).trim() == "true"))
    }

    async fn create_podman_builder(&mut self, name: &str, reserve: Option<u64>) -> Result<()> {
        let Daemon { cfg, host_network, img } = self.prepare_daemon(reserve).await?;
        self.ensure_pulled(&img).await?;

        let args = podman_args(name, host_network, img.noscheme());
        let mut cmd = self.cli()?;
        cmd.args(&args);
        let (succeeded, _, stderr) = cmd.exec().await?;
        let mut configured = Ok(());
        if !succeeded {
            let stderr = String::from_utf8_lossy(&stderr);
            // Created meanwhile (eg. by a concurrent `cargo green`)
            if !stderr.contains("already in use") {
                bail!("Failed to create builder container {name:?}: {stderr}")
            }
        } else if let Some(ref cfg) = cfg {
            // Read once it starts: no file of ours to keep around
            configured = self.podman(&["cp", cfg.as_str(), &format!("{name}:{CONFIG}")]).await;
        }
        if let Some(cfg) = cfg {
            let _ = fs().remove_file(&cfg);
        }
        configured?;
        self.podman(&["start", name]).await?;
        if self.builder.image.is_none() {
            self.builder.image = Some(img);
        }
        Ok(())
    }

    /// The managed builder's container, if there's one
    pub(crate) async fn our_podman_builders(&self) -> Result<Vec<String>> {
        let found = self.podman_running(MANAGED).await?.is_some();
        Ok(if found { vec![MANAGED.to_owned()] } else { vec![] })
    }

    /// Removes the managed builder's container and its state, if any
    pub(crate) async fn remove_podman_builder(&self) -> Result<()> {
        self.podman(&["rm", "--force", "--ignore", MANAGED]).await?;
        self.podman(&["volume", "rm", "--force", MANAGED]).await
    }

    async fn podman(&self, args: &[&str]) -> Result<()> {
        let mut cmd = self.cli()?;
        cmd.args(args);
        let (succeeded, _, stderr) = cmd.exec().await?;
        if !succeeded {
            let stderr = String::from_utf8_lossy(&stderr);
            return Err(anyhow!("Failed `podman {}`: {stderr}", args.join(" ")));
        }
        Ok(())
    }
}

/// `podman create` arguments for a container running `buildkitd`, its state in a volume
#[must_use]
fn podman_args(name: &str, host_network: bool, img: &str) -> Vec<String> {
    let mut args = vec!["create".to_owned(), "--privileged".to_owned()];
    args.extend(["--name".to_owned(), name.to_owned()]);
    args.push(format!("--volume={name}:/var/lib/buildkit"));
    if host_network {
        args.push("--network=host".to_owned());
    }
    args.push(img.to_owned());
    // The image's entrypoint is buildkitd: these are its flags
    args.push("--allow-insecure-entitlement=network.host".to_owned());
    args
}

#[test]
fn podman_args_run_buildkitd() {
    let args = podman_args(MANAGED, false, "docker.io/moby/buildkit:v1@sha256:01");
    assert_eq!(
        args.join(" "),
        "create --privileged --name supergreen-buildkitd --volume=supergreen-buildkitd:/var/lib/buildkit docker.io/moby/buildkit:v1@sha256:01 --allow-insecure-entitlement=network.host"
    );
    let args = podman_args("b", true, "img");
    assert!(args.contains(&"--network=host".to_owned()));
}
