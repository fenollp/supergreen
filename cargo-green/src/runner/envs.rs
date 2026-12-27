//! The env vars runners read, and those that change no build

use std::ffi::OsStr;

use super::Runner;
use crate::{proxies::PROXY_VARS, redact::Vars};

impl Runner {
    /// Selects envs used by runner, once.
    ///
    /// * <https://docs.docker.com/engine/reference/commandline/cli/#environment-variables>
    ///   * `BUILDKIT_PROGRESS`
    ///   * `DOCKER_*`
    ///   * `HTTP_PROXY`
    ///   * `HTTPS_PROXY`
    ///   * `NO_COLOR`
    ///   * `NO_PROXY` (and all three in lowercase)
    /// * <https://docs.docker.com/build/building/variables/#build-tool-configuration-variables>
    ///   * `BUILDKIT_*`
    ///   * `BUILDX_*`
    ///   * `EXPERIMENTAL_BUILDKIT_*`
    pub(crate) fn envs(env: &Vars) -> impl IntoIterator<Item = (&String, &String)> {
        env.iter().filter(|(k, _)| Self::is_env(k))
    }

    /// Whether this variable is used by runners. See [`Runner::envs`].
    #[must_use]
    pub(crate) fn is_env(var: &str) -> bool {
        [
            PATH!(), // Required at least on macOS
            NO_COLOR!(),
        ]
        .contains(&var)
            || PROXY_VARS.contains(&var)
            || ["BUILDKIT_", "BUILDX_", "DOCKER_", "EXPERIMENTAL_BUILDKIT_"]
                .iter()
                .any(|prefix| var.starts_with(prefix))
    }

    /// Strip out envs that don't affect a build's outputs:
    pub(crate) fn buildnoop_envs(&self) -> Vec<&OsStr> {
        let mut noops = vec![
            // Common regardless of Runner
            OsStr::new(NO_COLOR!()),
            OsStr::new(PATH!()),
        ];
        noops.extend(PROXY_VARS.iter().map(OsStr::new)); // How downloads get here, not what they are
        if *self == Self::Docker {
            noops.extend_from_slice(&[
                OsStr::new("BUILDKIT_COLORS"),
                OsStr::new(BUILDKIT_HOST!()),
                OsStr::new("BUILDKIT_PROGRESS"),
                OsStr::new("BUILDKIT_TTY_LOG_LINES"),
                OsStr::new(BUILDX_BUILDER!()),
                OsStr::new("BUILDX_CPU_PROFILE"),
                OsStr::new("BUILDX_MEM_PROFILE"),
                OsStr::new(DOCKER_CONTEXT!()),
                OsStr::new("DOCKER_DEFAULT_PLATFORM"),
                OsStr::new("DOCKER_HIDE_LEGACY_COMMANDS"),
                OsStr::new(DOCKER_HOST!()),
            ]);
        }
        if self.is_buildctl() {
            noops.extend_from_slice(&[
                OsStr::new("BUILDKIT_COLORS"),
                OsStr::new(BUILDKIT_HOST!()),
                OsStr::new("BUILDKIT_PROGRESS"),
                OsStr::new("BUILDKIT_TTY_LOG_LINES"),
            ]);
        }
        noops
    }
}

#[cfg(test)]
mod env_vy {
    use super::Runner;
    use crate::redact::Vars;

    #[test]
    fn runners_get_only_their_envs() {
        let env = Vars::from([
            ("DOCKER_HOST", "ssh://x"),
            ("HOME", "/home/runner"),
            ("NIX_PATH", "x"),
            ("USER", "runner"),
            ("XDG_RUNTIME_DIR", "/run/user/1001"),
        ]);
        let envs: Vec<_> = Runner::envs(&env).into_iter().map(|(var, _)| var.as_str()).collect();
        assert_eq!(envs, ["DOCKER_HOST"], "Nix's are its own");
    }
}
