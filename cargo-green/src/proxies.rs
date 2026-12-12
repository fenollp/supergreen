//! Proxy settings: who gets them, and how. Never through a Containerfile: that'd show passwords, and
//! miss the cache whenever they change.
//!
//! * The daemon of the builder we manage, for what BuildKit itself downloads (`ADD`s, `FROM`s):
//!   it only reads its own environment, see [`Proxies::driver_opts`].
//! * `RUN`s with network access. These don't see the daemon's environment, but BuildKit hands them
//!   the build args by these names, with no need for an `ARG`, and leaves them out of cache keys.
//!   See [`Proxies::build_args`] and
//!   <https://docs.docker.com/reference/dockerfile/#predefined-args>.

use crate::{
    redact::{Vars, hide_password},
    remote::RemoteDaemon,
};

/// Both cases, as Go reads both
pub(crate) const PROXY_VARS: &[&str] =
    &[HTTP_PROXY!(), HTTPS_PROXY!(), NO_PROXY!(), http_proxy!(), https_proxy!(), no_proxy!()];

/// How a `docker-container` builder's `--driver-opt`s name its daemon's environment variables
const ENV: &str = "env.";

const BUILD_ARG: &str = "--build-arg=";

/// Proxy settings: variable => value
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Proxies(Vars);

impl Proxies {
    /// Those set and not empty (as Go reads them)
    #[must_use]
    pub(crate) fn from_env(env: &Vars) -> Self {
        let set = |&var: &&str| env.get_nonempty(var).map(|val| (var.to_owned(), val.to_owned()));
        Self(PROXY_VARS.iter().filter_map(set).collect())
    }

    /// Those of `env`, when builds run on the local daemon (they may not hold for another host's,
    /// e.g. `localhost:3128`): through the default socket or another local one (e.g. rootless
    /// Docker's `unix:///run/user/1000/docker.sock`).
    /// Pooled daemons are remote ones: what counts is their address, not our pool's local socket.
    #[must_use]
    pub(crate) fn for_daemon(env: &Vars, remote: Option<&RemoteDaemon>) -> Self {
        if remote.is_none_or(|daemon| matches!(daemon.url().scheme(), "unix" | "npipe")) {
            Self::from_env(env)
        } else {
            Self::default()
        }
    }

    /// Those an existing builder got created with, see [`Self::driver_opts`]
    #[must_use]
    pub(crate) fn from_driver_opts(opts: &Vars) -> Self {
        let proxy = |(opt, val): (&String, &String)| {
            let var = opt.strip_prefix(ENV).filter(|var| PROXY_VARS.contains(var))?;
            Some((var.to_owned(), val.to_owned()))
        };
        Self(opts.iter().filter_map(proxy).collect())
    }

    /// `docker buildx create` arguments setting these in the daemon's environment.
    ///
    /// `--driver-opt` reads CSV: values with commas (e.g. `NO_PROXY=localhost,.corp`) get quoted.
    pub(crate) fn driver_opts(&self) -> impl Iterator<Item = String> {
        self.0.iter().map(|(var, val)| {
            let opt = format!("{ENV}{var}={val}");
            if opt.contains([',', '"']) {
                format!("--driver-opt=\"{}\"", opt.replace('"', "\"\""))
            } else {
                format!("--driver-opt={opt}")
            }
        })
    }

    /// `docker buildx build` arguments setting these in `RUN`s' environment.
    /// No whitespace: not in URLs, and only around `NO_PROXY`'s commas, where it means nothing.
    pub(crate) fn build_args(&self) -> impl Iterator<Item = String> {
        self.0.iter().map(|(var, val)| {
            format!("{BUILD_ARG}{var}={}", val.split_whitespace().collect::<String>())
        })
    }

    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Whether a build's argument is one of [`Proxies::build_args`]
#[must_use]
pub(crate) fn is_proxy_build_arg(arg: &str) -> bool {
    let var = arg.strip_prefix(BUILD_ARG).and_then(|arg| arg.split_once('='));
    var.is_some_and(|(var, _)| PROXY_VARS.contains(&var))
}

/// Whether some `RUN` of this Containerfile has network access
#[must_use]
pub(crate) fn any_run_has_network(containerfile: &str) -> bool {
    containerfile
        .lines()
        .filter_map(|line| line.strip_prefix("RUN "))
        .any(|run| !run.starts_with("--network=none "))
}

#[test]
fn runs_with_network() {
    assert!(any_run_has_network("FROM a\nRUN \\\n  --mount=x \\\n  curl"));
    assert!(any_run_has_network("RUN --network=none \\\n  x\nFROM b\nRUN apt-get"));
    assert!(!any_run_has_network("FROM a\nRUN --network=none \\\n  x\nADD https://b /"));
}

/// A command's argument, with the password of any [`Proxies::driver_opts`] or
/// [`Proxies::build_args`] kept out
#[must_use]
pub(crate) fn redact_proxy_arg(arg: &str) -> String {
    let proxy = || {
        let prefix = if arg.starts_with(BUILD_ARG) { BUILD_ARG } else { ENV };
        let (start, opt) = arg.split_once(prefix)?;
        let (var, val) = opt.split_once('=').filter(|(var, _)| PROXY_VARS.contains(var))?;
        Some(format!("{start}{prefix}{var}={}", hide_password(val)))
    };
    proxy().unwrap_or_else(|| arg.to_owned())
}

/// What `docker buildx inspect` says of a builder, without the passwords of its [`Proxies`]
#[must_use]
pub(crate) fn redact_inspected(text: &str) -> String {
    text.split_inclusive(char::is_whitespace).map(redact_proxy_arg).collect()
}

#[test]
fn redacting_inspected_builders() {
    let text = |password: &str| {
        format!(
            "Driver Options: env.HTTP_PROXY=\"http://me:{password}@p:1\" env.NO_PROXY=\"a, b\" image=\"x@sha256:1\"\nStatus:  running\n"
        )
    };
    assert_eq!(redact_inspected(&text("pw")), text("***"));
}

#[test]
fn redacting_proxy_args() {
    for (arg, shown) in [
        (
            "--driver-opt=env.HTTPS_PROXY=http://me:pw@p:3128",
            "--driver-opt=env.HTTPS_PROXY=http://me:***@p:3128",
        ),
        (
            "--driver-opt=\"env.http_proxy=http://me:pw@p:3128\"",
            "--driver-opt=\"env.http_proxy=http://me:***@p:3128\"",
        ),
        ("--driver-opt=\"env.NO_PROXY=a,b\"", "--driver-opt=\"env.NO_PROXY=a,b\""),
        ("--build-arg=https_proxy=http://me:pw@p", "--build-arg=https_proxy=http://me:***@p"),
        ("--build-arg=URL=http://me:pw@p", "--build-arg=URL=http://me:pw@p"),
        ("--driver-opt=image=moby/buildkit", "--driver-opt=image=moby/buildkit"),
    ] {
        assert_eq!(redact_proxy_arg(arg), shown);
    }
}
