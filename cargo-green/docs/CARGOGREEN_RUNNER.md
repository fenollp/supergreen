Pick which executor to use: `"docker"` (default), `"podman"`, `"buildkit"`, `"nix"`, `"bwrap"` or `"none"`.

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

Results of local code (eg. workspace members or path dependencies), and of crates built on some, are named after what that code's files hold: `cargo` names these the same across edits, results' names don't. These are the files of its build context (not what `.dockerignore` names, nor `.git` or target dirs): their names, kinds, exec bits and contents. So reverting an edit, or building a checkout as it was, reuses what was stored.

**Local packages see their own files**: their builds see what `cargo package --list` gives under the package (so not what it `exclude`s, nor what `.gitignore` names), the workspace root's own files (e.g. `Cargo.toml`, a `README.md` some `include_str!` reads) and the dir of the crate's root when that's out of the package. These get copied under `$XDG_CACHE_HOME/cargo-green/picked`, to a dir named after them (removed a day after it was last used): that's the build context. So edits to other workspace members, or to files the package doesn't list, neither rename nor rebuild its results. Builds reading other files fail (e.g. a `build.rs` reading `../proto/`): list these in the package (see [`include`](https://doc.rust-lang.org/cargo/reference/manifest.html#the-exclude-and-include-fields)), or have them built again seeing all of the workspace with experiment [`packagelistfallback`](#cargogreen_experiment).

When a build takes over 5 seconds, a background thread looks at a few stored results: it removes bad ones, and those no build wanted for 30 days. Builds never wait on it.

Per runner:
* `none`: the above runner-specific environment variables are ineffective and they are ignored.
  This includes those picking where builds run (eg. `$DOCKER_HOST` or `$BUILDX_BUILDER`): nothing gets built there.
  `rustc` and build scripts run directly on the host, and the results cache is only read: what previous runs with a runner stored gets reused, nothing new is stored. Only a result made by the very recipe a runner would build with, its dependencies' recipes included, gets reused (results of other recipes are kept, until unused for long, so going back to another `cargo-green` reuses its results), local code's included (see above): the rest runs on the host.
* `buildkit`: builds go straight to a `buildkitd` through `buildctl` (found on `$PATH`), BuildKit's own client: no Docker CLI, nor buildx, needed. The daemon is the one at [`$BUILDKIT_HOST`](https://github.com/moby/buildkit#quick-start) (`unix:///run/buildkit/buildkitd.sock` by default; also `tcp://…`, with TLS files from [`$CARGOGREEN_BUILDKIT_TLSDIR`](#cargogreen_buildkit_tlsdir), `ssh://user@host`, running `buildctl dial-stdio` there, or e.g. `docker-container://buildx_buildkit_supergreen0` for a buildx builder's). When `$BUILDKIT_HOST` is set, that daemon is the builder: none gets set up (and what follows isn't available). Else, with a `docker` CLI that has buildx, a builder gets set up and managed as with `docker` (see [`$BUILDX_BUILDER`](#buildx_builder): only `docker-container` builders, as `buildctl` reaches their daemon through their container; `BUILDX_BUILDER=` sets up none), and `cargo green supergreen builder` and `push`, and what the builder's cache and the local images say of images' digests, are available. Without buildx: none of these, and the daemon is `buildctl`'s default. Same recipes as `docker`'s, so the same results. Images get locked by asking their registry only.
* `podman`: builds go through `buildctl` too (found on `$PATH`), to a `buildkitd` running in a podman container, as `BUILDKIT_HOST=podman-container://supergreen-buildkitd`: Podman's own builds (Buildah's) can't build these recipes. That container gets created (with the same image and daemon config as `docker`'s managed builder, its cache in a volume of the same name) and started when needed. [`$BUILDX_BUILDER`](#buildx_builder) names another (existing) container to use, `BUILDX_BUILDER=` uses none (`buildctl`'s default daemon then), and when `$BUILDKIT_HOST` is set that daemon is the builder. `cargo green supergreen builder` shows `buildctl debug workers`, `cargo green clean` removes that container and its volume, `push` and locking images with what local images say go through `podman`. Same recipes as `docker`'s, so the same results. This is how to use Podman: e.g. `CARGOGREEN_RUNNER=podman cargo green build`.
* `nix`: the stages BuildKit would build get built by `nix-build` (found on `$PATH`), as derivations running the same commands at the same paths. When the base's OS packages get pinned (on Debian images, see [`add`](#cargogreen_add_apt): the default; Nix builds having no network, bubblewrap resolves them), its image's layers get fetched by digest (from Docker Hub's [mirrors](#cargogreen_registry_mirrors) first) and its RUNs replayed, offline, within Nix's sandbox: what gets built atop it then comes out the same bits as with BuildKit, so results are shared with the other runners, and reused with runner `none`. Otherwise only the base's official Rust toolchain is kept: crates that don't link (libraries' `.rlib`s and `.rmeta`s) still come out the same bits, but what links (binaries, proc-macros, build scripts, and C code build scripts compile) gets linked with Nix's C toolchain, and doesn't run outside of Nix. These results get stored under names of their own (`out-<hash>.nix.tar.zst`): `nix` builds share them with each other only. With experiment [`nixcrates`](#cargogreen_experiment), that second way is always taken, so crates get shared across Nix projects. The above runner-specific environment variables are ignored, Nix's own (`$NIX_*`, `$XDG_*`, `$HOME`, `$USER`, `$TMPDIR`) are forwarded: Nix's settings (e.g. `$NIX_REMOTE`, `builders`, `substituters`) pick where builds run and where results get cached. Builds have no network access. Nix needs to have its sandbox on and to allow user namespaces within it: `cargo green supergreen doctor` checks that.
* `bwrap`: stages get built right on the host by [bubblewrap](https://github.com/containers/bubblewrap) (`bwrap`, found on `$PATH`), without a daemon: base images are pulled from their registry (Docker Hub's through [`$CARGOGREEN_REGISTRY_MIRRORS`](#cargogreen_registry_mirrors) first), then each RUN writes to a directory of its own, through an overlay mount, as root in a user namespace: a root that is your own user outside of it, that sees the image's files and none of the host's (but for what the stage mounts, read-only). Packages get installed into these directories, never onto the host, which only needs `bwrap`, `tar` and `git`. Same base image, same commands, same paths: results (linked outputs included) are the same bits as with BuildKit. Stages are kept under `$XDG_CACHE_HOME/cargo-green/bwrap`, named after what they're made of: for those reading your local code, its files' contents (not what `.dockerignore` names, nor `.git` or target dirs). This needs unprivileged user namespaces, overlayfs within them (Linux 5.11+), bubblewrap 0.10+, and `tar` and `git` on the host: `cargo green supergreen doctor` checks the first two.

*Use by setting this environment variable (no `Cargo.toml` setting):*
```shell
export CARGOGREEN_RUNNER="docker"
```

