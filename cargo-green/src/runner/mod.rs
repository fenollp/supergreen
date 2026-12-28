use std::{fmt, str::FromStr};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

mod envs;
mod executable;

#[cfg(test)]
pub(crate) use self::executable::FAKE_EXECUTABLE;

pub(crate) const RUNNERS: &[Runner] =
    &[Runner::Docker, Runner::Podman, Runner::Buildkit, Runner::Nix, Runner::Bwrap, Runner::None];

#[derive(Debug, Copy, Clone, Default, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Runner {
    #[default]
    Docker,
    /// Builds through `buildctl`, with a `buildkitd` in a podman container: see [`crate::podman`]
    Podman,
    /// Builds through `buildctl`, with the `buildkitd` at `$BUILDKIT_HOST`: no Docker CLI needed
    Buildkit,
    /// Builds with Nix, see [`crate::nix`]
    Nix,
    /// Builds with bubblewrap, see [`crate::bwrap`]
    Bwrap,
    None,
}

impl fmt::Display for Runner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Docker => write!(f, "docker"),
            Self::Podman => write!(f, "podman"),
            Self::Buildkit => write!(f, "buildkit"),
            Self::Nix => write!(f, "nix"),
            Self::Bwrap => write!(f, "bwrap"),
            Self::None => write!(f, "none"),
        }
    }
}

impl FromStr for Runner {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "docker" => Ok(Self::Docker),
            "podman" => Ok(Self::Podman),
            "buildkit" => Ok(Self::Buildkit),
            "nix" => Ok(Self::Nix),
            "bwrap" => Ok(Self::Bwrap),
            "none" => Ok(Self::None),
            _ => {
                let all: Vec<_> = RUNNERS.iter().map(ToString::to_string).collect();
                bail!("Runner must be one of {all:?}")
            }
        }
    }
}

/// What builds a runner's stages: each one's what the runner predicates below tell apart
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) enum Backend {
    /// BuildKit, through `docker buildx`: see [`crate::build`]
    Buildx,
    /// BuildKit, through `buildctl`, its own client: see [`crate::buildctl`]
    Buildctl,
    /// `nix-build`, see [`crate::nix`]
    Nix,
    /// bubblewrap, see [`crate::bwrap`]
    Bwrap,
}

impl Backend {
    /// What to ask for, to report an issue with builds
    #[must_use]
    pub(crate) fn infos(self, runner: Runner) -> String {
        match self {
            Self::Nix => "* nix-build --version\n* nix config show".to_owned(),
            Self::Bwrap => "* bwrap --version\n* uname -a".to_owned(),
            Self::Buildctl => {
                "* buildctl --version\n* buildctl debug info\n* buildctl debug workers".to_owned()
            }
            Self::Buildx => {
                format!("* {runner} buildx version\n* {runner} info\n* {runner} buildx ls")
            }
        }
    }
}

impl Runner {
    /// What builds its stages: nothing for `none`, with which `rustc` and build scripts run on the host
    #[must_use]
    pub(crate) fn backend(&self) -> Option<Backend> {
        match self {
            Self::Docker => Some(Backend::Buildx),
            Self::Podman | Self::Buildkit => Some(Backend::Buildctl),
            Self::Nix => Some(Backend::Nix),
            Self::Bwrap => Some(Backend::Bwrap),
            Self::None => None,
        }
    }

    #[must_use]
    pub(crate) fn is_none(&self) -> bool {
        self.backend().is_none()
    }

    #[must_use]
    pub(crate) fn is_nix(&self) -> bool {
        self.backend() == Some(Backend::Nix)
    }

    #[must_use]
    pub(crate) fn is_bwrap(&self) -> bool {
        self.backend() == Some(Backend::Bwrap)
    }

    /// Whether it builds with BuildKit
    #[must_use]
    pub(crate) fn is_buildkit(&self) -> bool {
        matches!(self.backend(), Some(Backend::Buildx | Backend::Buildctl))
    }

    /// Whether it builds through `buildctl`, BuildKit's own client
    #[must_use]
    pub(crate) fn is_buildctl(&self) -> bool {
        self.backend() == Some(Backend::Buildctl)
    }

    /// Whether it is a Docker-like CLI: to manage builders, inspect caches and images, ...
    /// Runners building through `buildctl` may have one besides: see [`crate::green::Green::cli`]
    #[must_use]
    pub(crate) fn has_cli(&self) -> bool {
        self.backend() == Some(Backend::Buildx)
    }

    /// The program it runs. Nix's siblings (eg. nix-store) are found next to its.
    #[must_use]
    fn program(&self) -> String {
        match self.backend() {
            Some(Backend::Nix) => "nix-build".to_owned(),
            Some(Backend::Buildctl) => "buildctl".to_owned(),
            _ => self.to_string(),
        }
    }
}

#[test]
fn runners_backends() {
    let backends: Vec<_> =
        RUNNERS.iter().map(|runner| (runner.to_string(), runner.backend())).collect();
    assert_eq!(
        backends,
        [
            ("docker".to_owned(), Some(Backend::Buildx)),
            ("podman".to_owned(), Some(Backend::Buildctl)),
            ("buildkit".to_owned(), Some(Backend::Buildctl)),
            ("nix".to_owned(), Some(Backend::Nix)),
            ("bwrap".to_owned(), Some(Backend::Bwrap)),
            ("none".to_owned(), None),
        ]
    );
    assert_eq!(Runner::Nix.program(), "nix-build");
    assert_eq!(Runner::Podman.program(), "buildctl");
    assert_eq!(Runner::Docker.program(), "docker");
}

#[test]
fn runner_is_what() {
    assert!(!Runner::Docker.is_none());
    assert!(!Runner::Podman.is_none());
    assert!(!Runner::Nix.is_none());
    assert!(Runner::None.is_none());

    assert!(Runner::Docker.is_buildkit());
    assert!(Runner::Podman.is_buildkit());
    assert!(Runner::Buildkit.is_buildkit());
    assert!(!Runner::Nix.is_buildkit());
    assert!(!Runner::None.is_buildkit());

    assert!(Runner::Buildkit.is_buildctl());
    assert!(!Runner::Docker.is_buildctl());

    assert!(Runner::Docker.has_cli());
    assert!(!Runner::Podman.has_cli());
    assert!(Runner::Podman.is_buildctl());
    assert!(!Runner::Buildkit.has_cli());
    assert!(!Runner::Bwrap.has_cli());

    for runner in RUNNERS {
        assert_eq!(runner.to_string().parse::<Runner>().unwrap(), *runner);
    }
}
