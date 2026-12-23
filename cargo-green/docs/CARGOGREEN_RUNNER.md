Pick which executor to use: `"docker"` (default), `"podman"`, `"nix"`, `"bwrap"` or `"none"`.

The [runner gets forwarded these environment variables](https://docs.docker.com/engine/reference/commandline/cli/#environment-variables):
* `$BUILDKIT_COLORS`
* [`$BUILDKIT_HOST`](https://docs.docker.com/build/building/variables/#buildkit_host)
* `$BUILDKIT_PROGRESS`
* `$BUILDKIT_TTY_LOG_LINES`
* `$BUILDX_BAKE_GIT_AUTH_HEADER`
* `$BUILDX_BAKE_GIT_AUTH_TOKEN`
* `$BUILDX_BAKE_GIT_SSH`
* [`$BUILDX_BUILDER`](https://docs.docker.com/build/building/variables/#buildx_builder)
* [`$DOCKER_BUILDKIT`](https://docs.docker.com/build/buildkit/#getting-started)
* `$BUILDX_CONFIG`
* `$BUILDX_CPU_PROFILE`
* `$BUILDX_EXPERIMENTAL`
* `$BUILDX_GIT_CHECK_DIRTY`
* `$BUILDX_GIT_INFO`
* `$BUILDX_GIT_LABELS`
* `$BUILDX_MEM_PROFILE`
* `$BUILDX_METADATA_PROVENANCE`
* `$BUILDX_METADATA_WARNINGS`
* `$BUILDX_NO_DEFAULT_ATTESTATIONS`
* `$BUILDX_NO_DEFAULT_LOAD`
* `$DOCKER_API_VERSION`
* `$DOCKER_CERT_PATH`
* `$DOCKER_CONFIG`
* `$DOCKER_CONTENT_TRUST`
* `$DOCKER_CONTENT_TRUST_SERVER`
* [`$DOCKER_CONTEXT`](https://docs.docker.com/reference/cli/docker/#environment-variables)
* `$DOCKER_DEFAULT_PLATFORM`
* `$DOCKER_HIDE_LEGACY_COMMANDS`
* [`$DOCKER_HOST`](https://docs.docker.com/engine/security/protect-access/)
* `$DOCKER_TLS`
* `$DOCKER_TLS_VERIFY`
* `$EXPERIMENTAL_BUILDKIT_SOURCE_POLICY`
* `$HTTP_PROXY`, `$HTTPS_PROXY` and `$NO_PROXY` (and `$http_proxy`, `$https_proxy` and `$no_proxy`)

When builds run on the local daemon, these proxy settings also go to:
* the builder `cargo green` manages, for what BuildKit downloads itself (eg. `ADD`ed URLs). Should they change, that builder gets re-created, keeping its cache.
* the steps of a build, when some have [network access](#cargogreen_pkg_expr_network). Changing them doesn't miss the cache, and they don't get written to [`$CARGOGREEN_FINAL_PATH`](#cargogreen_final_path).

Results of local code (eg. workspace members or path dependencies) and of crates built on some are never stored in the results cache: `cargo` names these the same across edits, so they would be reused stale.

When a build takes over 5 seconds, a background thread looks at a few stored results: it removes bad ones, and those no build wanted for 30 days. Builds never wait on it.

Per runner:
* `none`: the above runner-specific environment variables are ineffective and they are ignored.
  This includes those picking where builds run (eg. `$DOCKER_HOST` or `$BUILDX_BUILDER`): nothing gets built there.
  `rustc` and build scripts run directly on the host, and the results cache is only read: what previous runs with a runner stored gets reused, nothing new is stored. Only a result made by the very recipe a runner would build with, its dependencies' recipes included, gets reused (results of other recipes are kept, until unused for long, so going back to another `cargo-green` reuses its results), and none of local code, as its edits change no names: the rest runs on the host.
* `nix`: the stages BuildKit would build get built by `nix-build` (found on `$PATH`), as derivations running the same commands at the same paths, with the same official Rust toolchains: crates that don't link (libraries' `.rlib`s and `.rmeta`s) come out the same bits as with BuildKit. What links (binaries, proc-macros, build scripts) gets linked with Nix's C toolchain: these are Nix's own, and don't run outside of it. So is C code that build scripts compile (e.g. with the `cc` crate), which ends up in their crate's `.rlib`. So `nix` results get stored under names of their own (`out-<hash>.nix.tar.zst`): `nix` builds share results with each other only. The above runner-specific environment variables are ignored, Nix's own (`$NIX_*`, `$XDG_*`, `$HOME`, `$USER`, `$TMPDIR`) are forwarded: Nix's settings (e.g. `$NIX_REMOTE`, `builders`, `substituters`) pick where builds run and where results get cached. Packages added with `$CARGOGREEN_ADD_APT` or `$CARGOGREEN_ADD_APK` are not installed, nor do builds have network access. Nix needs to have its sandbox on and to allow user namespaces within it: `cargo green supergreen doctor` checks that.
* `bwrap`: stages get built right on the host by [bubblewrap](https://github.com/containers/bubblewrap) (`bwrap`, found on `$PATH`), without a daemon: base images are pulled from their registry (Docker Hub's through [`$CARGOGREEN_REGISTRY_MIRRORS`](#cargogreen_registry_mirrors) first), then each RUN writes to a directory of its own, through an overlay mount, as root in a user namespace: a root that is your own user outside of it, that sees the image's files and none of the host's (but for what the stage mounts, read-only). Packages get installed into these directories, never onto the host, which only needs `bwrap`, `tar` and `git`. Same base image, same commands, same paths: results (linked outputs included) are the same bits as with BuildKit. Stages that don't depend on your local code are kept under `$XDG_CACHE_HOME/cargo-green/bwrap`. This needs unprivileged user namespaces, overlayfs within them (Linux 5.11+), bubblewrap 0.10+, and `tar` and `git` on the host: `cargo green supergreen doctor` checks the first two.

*Use by setting this environment variable (no `Cargo.toml` setting):*
```shell
export CARGOGREEN_RUNNER="docker"
```

