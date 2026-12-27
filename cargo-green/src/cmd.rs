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
    /// Calls the runner: with runner `buildkit` that's `buildctl`, even when there's a [`Green::cli`]
    pub(crate) fn cmd(&self) -> Result<Cmd> {
        if !self.runner.is_buildctl() {
            return self.cli();
        }
        let mut cmd = self.cmd_of(self.runner.executable()?, false);
        if let Some(name) = self.builder.name.as_deref()
            && self.builder.driver == Some(Driver::DockerContainer)
        {
            // The managed builder's daemon, rather than $BUILDKIT_HOST's default
            cmd.env(BUILDKIT_HOST!(), format!("docker-container://{}", builder_container(name)));
        }
        Ok(cmd)
    }

    /// Whether there's a Docker-like CLI: to manage builders, inspect caches and images, push, ...
    #[must_use]
    pub(crate) fn has_cli(&self) -> bool {
        self.runner.has_cli() || (self.runner.is_buildctl() && self.buildx.is_some())
    }

    /// Calls the Docker-like CLI: the runner itself, or with runner `buildkit` the `docker` found
    /// with buildx (see [`Green::find_buildx`])
    pub(crate) fn cli(&self) -> Result<Cmd> {
        let exe = match self.buildx {
            Some(ref docker) if self.runner.is_buildctl() => docker,
            _ => self.runner.executable()?,
        };
        Ok(self.cmd_of(exe, self.has_cli()))
    }

    /// With runner `buildkit`: finds a `docker` CLI that has buildx, for [`Green::cli`].
    /// Unless `$BUILDKIT_HOST` is set: that daemon is the builder, and buildx knows nothing of it.
    pub(crate) async fn find_buildx(&mut self) {
        if !self.runner.is_buildctl() {
            return;
        }
        if let Some(host) = self.runner_env(BUILDKIT_HOST!()) {
            return info!("not looking for buildx: {BUILDKIT_HOST}={host:?} is the builder");
        }
        let docker = match which::which("docker").map(Utf8PathBuf::try_from) {
            Ok(Ok(docker)) => docker,
            Ok(Err(e)) => return info!("no docker CLI with buildx: {e}"),
            Err(e) => return info!("no docker CLI with buildx: {e}"),
        };
        let mut cmd = self.cmd_of(&docker, true);
        cmd.args(["buildx", "version"]);
        match cmd.exec().await {
            Ok((true, _, _)) => {
                info!("managing builders with {docker} buildx");
                self.buildx = Some(docker);
            }
            Ok((false, _, stderr)) => {
                info!("no docker CLI with buildx: {}", String::from_utf8_lossy(&stderr));
            }
            Err(e) => info!("no docker CLI with buildx: {e}"),
        }
    }

    fn cmd_of(&self, exe: &Utf8Path, cli: bool) -> Cmd {
        let pooled = self.pool.as_ref();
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
        if let Some(ref dir) = self.buildx_config
            && cli
        {
            cmd.env(BUILDX_CONFIG!(), dir); // Overwrite to use our pooled socket
        }

        Cmd { actual: cmd, verbose: self.verbose }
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
        green.buildx = buildx.then(|| "/usr/bin/docker".into());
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
        green.builder.driver = Some(Driver::DockerContainer);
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
        green.find_buildx().await;
        assert_eq!(green.buildx, None);
        assert!(!green.has_cli());
    }

    #[test]
    fn only_runner_buildkit_uses_buildx_found() {
        let mut green = Green { runner: Runner::Docker, ..Default::default() };
        green.buildx = Some("/elsewhere/docker".into());
        let [cmd, cli] = calls(&green);
        assert_eq!(cmd, "DOCKER_BUILDKIT=1 /usr/bin/buildctl ");
        assert_eq!(cli, cmd);
        green.runner = Runner::Nix;
        assert!(!green.has_cli());
    }
}
