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

impl Runner {
    #[must_use]
    pub(crate) fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    #[must_use]
    pub(crate) fn is_nix(&self) -> bool {
        matches!(self, Self::Nix)
    }

    #[must_use]
    pub(crate) fn is_bwrap(&self) -> bool {
        matches!(self, Self::Bwrap)
    }

    /// Whether it builds with BuildKit
    #[must_use]
    pub(crate) fn is_buildkit(&self) -> bool {
        matches!(self, Self::Docker | Self::Podman | Self::Buildkit)
    }

    /// Whether it builds through `buildctl`, BuildKit's own client
    #[must_use]
    pub(crate) fn is_buildctl(&self) -> bool {
        matches!(self, Self::Buildkit | Self::Podman)
    }

    /// Whether it is a Docker-like CLI: to manage builders, inspect caches and images, ...
    /// Runners building through `buildctl` may have one besides: see [`crate::green::Green::cli`]
    #[must_use]
    pub(crate) fn has_cli(&self) -> bool {
        matches!(self, Self::Docker)
    }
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
