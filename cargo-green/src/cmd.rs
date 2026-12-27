use std::{
    ffi::OsStr,
    ops::{Deref, DerefMut},
    process::{Output, Stdio},
};

use anyhow::{Result, anyhow};
use camino::{Utf8Path, Utf8PathBuf};
use log::info;
use tokio::process::Command;

use crate::{
    all_our_envs::BUILDKIT_HOST,
    builder::{Driver, builder_container},
    green::Green,
    proxies::redact_proxy_arg,
    redact::Redacted,
    remote::Pooled,
    runner::Runner,
};

impl Green {
    /// Calls the runner: that's `buildctl` for those building through it, even with a [`Green::cli`]
    pub(crate) fn cmd(&self) -> Result<Cmd> {
        if !self.runner.is_buildctl() {
            return self.cli();
        }
        let mut cmd = self.cmd_of(self.runner.executable()?, false);
        // The managed builder's daemon, rather than $BUILDKIT_HOST's default
        if let Some(name) = self.builder.name.as_deref() {
            if self.runner == Runner::Podman {
                cmd.env(BUILDKIT_HOST!(), format!("podman-container://{name}"));
            } else if self.computed.builder_driver == Some(Driver::DockerContainer) {
                let host = format!("docker-container://{}", builder_container(name));
                cmd.env(BUILDKIT_HOST!(), host);
            }
        }
        Ok(cmd)
    }

    /// Whether there's a Docker-like CLI: to inspect images, push, ...
    #[must_use]
    pub(crate) fn has_cli(&self) -> bool {
        self.runner.has_cli() || (self.runner.is_buildctl() && self.computed.cli_path.is_some())
    }

    /// Whether there are buildx builders: to manage, and inspect the caches of
    #[must_use]
    pub(crate) fn has_builders(&self) -> bool {
        self.runner.has_cli()
            || (self.runner == Runner::Buildkit && self.computed.cli_path.is_some())
    }

    /// Calls the Docker-like CLI: the runner itself, or for those building through `buildctl`
    /// the one found besides (see [`Green::find_cli`])
    pub(crate) fn cli(&self) -> Result<Cmd> {
        let exe = match self.computed.cli_path {
            Some(ref cli) if self.runner.is_buildctl() => cli,
            _ => self.runner.executable()?,
        };
        Ok(self.cmd_of(exe, self.has_builders()))
    }

    /// For runners building through `buildctl`, finds the CLI to use besides (see [`Green::cli`]):
    /// with `buildkit` a `docker` that has buildx, with `podman` podman.
    /// Unless `$BUILDKIT_HOST` is set: that daemon is the builder, and neither knows of it.
    pub(crate) async fn find_cli(&mut self) {
        if !self.runner.is_buildctl() {
            return;
        }
        if let Some(host) = self.runner_env(BUILDKIT_HOST!()) {
            return info!("not looking for a CLI: {BUILDKIT_HOST}={host:?} is the builder");
        }
        let (name, args): (_, &[_]) = match self.runner {
            Runner::Podman => ("podman", &["version"]),
            _ => ("docker", &["buildx", "version"]),
        };
        let found = match which::which(name).map(Utf8PathBuf::try_from) {
            Ok(Ok(found)) => found,
            Ok(Err(e)) => return info!("no {name} CLI: {e}"),
            Err(e) => return info!("no {name} CLI: {e}"),
        };
        let mut cmd = self.cmd_of(&found, false);
        cmd.args(args);
        match cmd.exec().await {
            Ok((true, _, _)) => {
                info!("managing builders with {found}");
                self.computed.cli_path = Some(found);
            }
            Ok((false, _, stderr)) => {
                info!("no usable {name} CLI: {}", String::from_utf8_lossy(&stderr));
            }
            Err(e) => info!("no usable {name} CLI: {e}"),
        }
    }

    fn cmd_of(&self, exe: &Utf8Path, cli: bool) -> Cmd {
        let pooled = self.computed.pool.as_ref();
        let mut cmd = Command::new(exe);
        cmd.kill_on_drop(true); // Underlying OS process dies with us
        cmd.stdin(Stdio::null());
        if false {
            cmd.arg("--debug");
        }
        cmd.env_clear(); // Pass all envs explicitly only
        if cli {
            cmd.env(DOCKER_BUILDKIT!(), "1"); // BuildKit is used by either runner

            if let Some(ref name) = self.builder.name {
                cmd.env(BUILDX_BUILDER!(), name);
            }
        }

        for (var, val) in Runner::envs(&self.env) {
            if [BUILDX_BUILDER!(), DOCKER_BUILDKIT!()].contains(&var.as_str()) {
                continue;
            }
            if pooled.is_some() {
                let pooled_away = [
                    BUILDKIT_HOST!(),
                    DOCKER_HOST!(),
                    DOCKER_TLS_VERIFY!(),
                    DOCKER_TLS!(),
                    DOCKER_CERT_PATH!(),
                ];
                if pooled_away.contains(&var.as_str()) {
                    continue;
                }
            }
            info!("passing through runner setting: ${:?}", Redacted(var, val));
            cmd.env(var, val);
        }

        if let Some(Pooled { var, addr }) = pooled {
            cmd.env(var, addr.as_str()); // Overwrite to use our pooled socket
        }
        if let Some(ref dir) = self.computed.buildx_config
            && cli
        {
            cmd.env(BUILDX_CONFIG!(), dir); // Overwrite to use our pooled socket
        }

        Cmd { actual: cmd, verbose: self.computed.verbose }
    }
}

pub(crate) struct Cmd {
    actual: Command,
    pub(crate) verbose: bool,
}

impl Cmd {
    /// Calling `program`, found or not.
    #[cfg(test)]
    pub(crate) fn fake(program: &str) -> Self {
        Self { actual: Command::new(program), verbose: false }
    }

    pub(crate) async fn exec(&mut self) -> Result<(bool, Vec<u8>, Vec<u8>)> {
        let call = self.show();
        let except_envs = &[OsStr::new(PATH!())]; // PATH regardless of Runner
        let envs = self.envs_string(except_envs);

        info!("Calling {envs} {call}");
        if self.verbose {
            eprintln!("Calling {envs} {call}");
        }

        let Output { status, stdout, stderr } =
            self.output().await.map_err(|e| anyhow!("Failed to spawn {envs} {call}: {e}"))?;

        Ok((status.success(), stdout, stderr))
    }

    pub(crate) fn envs_string(&self, except: &[&OsStr]) -> String {
        self.envs_redacted(except).join(" ")
    }

    /// As `VAR=value`, sorted and with secrets kept out
    #[must_use]
    pub(crate) fn envs_redacted(&self, except: &[&OsStr]) -> Vec<String> {
        self.as_std()
            .get_envs()
            .filter(|(k, _)| !except.contains(k))
            .map(|(k, v)| {
                let (k, v) = (k.to_string_lossy(), v.unwrap_or_default().to_string_lossy());
                format!("{:?}", Redacted(&k, &v))
            })
            .collect()
    }

    pub(crate) fn show(&self) -> String {
        let this = self.as_std();
        format!(
            "{command} {args}",
            command = this.get_program().to_string_lossy(),
            args = this
                .get_args()
                .map(|x| redact_proxy_arg(&x.to_string_lossy()))
                .collect::<Vec<_>>()
                .join(" ")
        )
    }
}

impl Deref for Cmd {
    type Target = Command;

    fn deref(&self) -> &Self::Target {
        &self.actual
    }
}

impl DerefMut for Cmd {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.actual
    }
}

#[cfg(test)]
mod tests {
    use camino::Utf8PathBuf;

    use crate::{
        builder::Driver,
        green::Green,
        redact::Vars,
        runner::{FAKE_EXECUTABLE, Runner},
    };

    fn calls(green: &Green) -> [String; 2] {
        let exe: &'static Utf8PathBuf = Box::leak(Box::new("/usr/bin/buildctl".into()));
        FAKE_EXECUTABLE.set(Some(exe));
        let show = |cmd: crate::cmd::Cmd| format!("{} {}", cmd.envs_string(&[]), cmd.show());
        [show(green.cmd().unwrap()), show(green.cli().unwrap())]
    }

    fn buildkit(buildx: bool) -> Green {
        let mut green = Green { runner: Runner::Buildkit, ..Default::default() };
        green.computed.cli_path = buildx.then(|| "/usr/bin/docker".into());
        green
    }

    #[test]
    fn buildctl_without_buildx_has_no_cli() {
        let green = buildkit(false);
        assert!(!green.has_cli());
        let [cmd, cli] = calls(&green);
        assert_eq!(cmd, " /usr/bin/buildctl ");
        assert_eq!(cli, cmd);
    }

    #[test]
    fn buildctl_with_buildx_builds_on_the_managed_builder() {
        let mut green = buildkit(true);
        assert!(green.has_cli());
        green.builder.name = Some("supergreen".to_owned());
        green.computed.builder_driver = Some(Driver::DockerContainer);
        let [cmd, cli] = calls(&green);
        assert_eq!(
            cmd,
            "BUILDKIT_HOST=docker-container://buildx_buildkit_supergreen0 /usr/bin/buildctl "
        );
        assert_eq!(cli, "BUILDX_BUILDER=supergreen DOCKER_BUILDKIT=1 /usr/bin/docker ");
    }

    #[test]
    fn buildctl_with_buildx_and_no_builder() {
        let green = buildkit(true);
        let [cmd, cli] = calls(&green);
        assert_eq!(cmd, " /usr/bin/buildctl ");
        assert_eq!(cli, "DOCKER_BUILDKIT=1 /usr/bin/docker ");
    }

    #[tokio::test]
    async fn no_buildx_for_buildkit_host() {
        let mut green = buildkit(false);
        green.env = Vars::from([(BUILDKIT_HOST!(), "tcp://bk:1234")]);
        green.find_cli().await;
        assert_eq!(green.computed.cli_path, None);
        assert!(!green.has_cli());
    }

    #[test]
    fn podman_builds_on_its_container_with_buildctl() {
        let mut green = Green { runner: Runner::Podman, ..Default::default() };
        green.computed.cli_path = Some("/usr/bin/podman".into());
        assert!(green.has_cli());
        assert!(!green.has_builders());
        green.builder.name = Some("supergreen-buildkitd".to_owned());
        let [cmd, cli] = calls(&green);
        assert_eq!(cmd, "BUILDKIT_HOST=podman-container://supergreen-buildkitd /usr/bin/buildctl ");
        assert_eq!(cli, " /usr/bin/podman ");
    }

    #[tokio::test]
    async fn no_podman_for_buildkit_host() {
        let mut green = Green { runner: Runner::Podman, ..Default::default() };
        green.env = Vars::from([(BUILDKIT_HOST!(), "tcp://bk:1234")]);
        green.find_cli().await;
        assert_eq!(green.computed.cli_path, None);
        let [cmd, _] = calls(&green);
        assert_eq!(cmd, "BUILDKIT_HOST=tcp://bk:1234 /usr/bin/buildctl ");
    }

    #[test]
    fn only_runner_buildkit_uses_buildx_found() {
        let mut green = Green { runner: Runner::Docker, ..Default::default() };
        green.computed.cli_path = Some("/elsewhere/docker".into());
        let [cmd, cli] = calls(&green);
        assert_eq!(cmd, "DOCKER_BUILDKIT=1 /usr/bin/buildctl ");
        assert_eq!(cli, cmd);
        green.runner = Runner::Nix;
        assert!(!green.has_cli());
    }
}
