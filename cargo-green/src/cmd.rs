use std::{
    ffi::OsStr,
    ops::{Deref, DerefMut},
    process::{Output, Stdio},
};

use anyhow::{Result, anyhow};
use log::info;
use tokio::process::Command;

use crate::{
    green::Green, proxies::redact_proxy_arg, redact::Redacted, remote::Pooled, runner::Runner,
};

impl Green {
    pub(crate) fn cmd(&self) -> Result<Cmd> {
        let pooled = self.pool.as_ref();
        let mut cmd = Command::new(self.runner.executable()?);
        cmd.kill_on_drop(true); // Underlying OS process dies with us
        cmd.stdin(Stdio::null());
        if false {
            cmd.arg("--debug");
        }
        cmd.env_clear(); // Pass all envs explicitly only
        if self.runner.has_cli() {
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
            && self.runner.has_cli()
        {
            cmd.env(BUILDX_CONFIG!(), dir); // Overwrite to use our pooled socket
        }

        Ok(Cmd { actual: cmd, verbose: self.verbose })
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
