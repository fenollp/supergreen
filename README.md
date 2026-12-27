# [`supergreen`](https://github.com/fenollp/supergreen) ~ Faster Rust builds!

[`cargo-green`](./cargo-green): a cached & remote-ready Rust projects builder.

`cargo-green` is
* a [`cargo`](https://doc.rust-lang.org/cargo/) plugin that sets a `$RUSTC_WRAPPER` then calls `cargo`.
* a [`RUSTC_WRAPPER`](https://doc.rust-lang.org/cargo/reference/environment-variables.html#environment-variables-cargo-reads) that builds Dockerfiles
* by forwarding `rustc` calls to [BuildKit](https://github.com/moby/buildkit) builders


![A rusty crab character named Ferris, featuring a unique hairstyle resembling 'Ruby Road', a vibrant and textured hairdo often seen in flamboyant red](./hack/logo2.png)


- [Installation](#installation)
- [Usage](#usage)
- [How it works](#how-it-works)
- [Remote execution](#remote-execution)
- [Caching](#caching)
- [Working offline](#working-offline)
- [Security](#security)
- [Configuration](#configuration)
  - [`$CARGOGREEN_LOG_PATH`](#cargogreen_log_path)
  - [`$CARGOGREEN_LOG`](#cargogreen_log)
  - [`$CARGOGREEN_LOG_STYLE`](#cargogreen_log_style)
  - [`$CARGOGREEN_RUNNER`](#cargogreen_runner)
  - [`$BUILDX_BUILDER`](#buildx_builder)
  - [`$CARGOGREEN_BUILDER_IMAGE`](#cargogreen_builder_image)
  - [`$CARGOGREEN_BUILDKIT_TLSDIR`](#cargogreen_buildkit_tlsdir)
  - [`$CARGOGREEN_SYNTAX_IMAGE`](#cargogreen_syntax_image)
  - [`$CARGOGREEN_REGISTRY_MIRRORS`](#cargogreen_registry_mirrors)
  - [`$CARGOGREEN_CACHE_IMAGES`](#cargogreen_cache_images)
  - [`$CARGOGREEN_CACHE_FROM_IMAGES`](#cargogreen_from_images)
  - [`$CARGOGREEN_CACHE_TO_IMAGES`](#cargogreen_to_images)
  - [`$CARGOGREEN_FINAL_PATH`](#cargogreen_final_path)
  - [`$CARGOGREEN_BASE_IMAGE`](#cargogreen_base_image)
  - [`$CARGOGREEN_SET_ENVS`](#cargogreen_set_envs)
  - [`$CARGOGREEN_PKG_<expr>`](#cargogreen_pkg_expr)
    - [`$CARGOGREEN_PKG_<expr>_NETWORK`](#cargogreen_pkg_expr_network)
    - [`$CARGOGREEN_PKG_<expr>_WRITABLE`](#cargogreen_pkg_expr_writable)
  - [`$CARGOGREEN_COMPONENTS`](#cargogreen_COMPONENTS)
  - [`$CARGOGREEN_ADD_APT`](#cargogreen_add_apt)
  - [`$CARGOGREEN_ADD_APK`](#cargogreen_add_apk)
  - [`$CARGOGREEN_EXPERIMENT`](#cargogreen_experiment)
  - [`$CARGOGREEN_TOML`](#cargogreen_toml)
- [Crate version expressions](#crate-version-expressions)
- [Alternatives](#alternatives)
- [Origins](#origins)

## Installation

```shell
cargo install --locked cargo-green
cargo install --locked --force --git https://github.com/fenollp/supergreen.git cargo-green

# Make sure $CARGO_HOME/bin is in your $PATH
which cargo-green
```

When building locally, ensure a runner is installed (see [`$CARGOGREEN_RUNNER`](#cargogreen_runner)), then check with `cargo green supergreen doctor`.

### Runners

| Runner | Linux | macOS | Windows | Results shared with |
|---|---|---|---|---|
| `docker` (default) | yes | yes, BuildKit runs in a Linux VM | yes, BuildKit runs in WSL 2 | `podman`, `bwrap` and `nix`, across all 3 platforms, for the same CPU architecture |
| `podman` | yes | yes, in a `podman machine` VM | yes, in a `podman machine` (WSL 2) | `docker`, `bwrap` and `nix` |
| `bwrap` | yes | no | within WSL 2 | `docker`, `podman` and `nix` |
| `nix` | yes | no | within WSL 2 | `docker`, `podman` and `bwrap`, when OS packages get pinned (the default on Debian images). Else, or with experiment `nixcrates`: none, its results are named apart (`out-….nix.tar.zst`), as what it links isn't BuildKit's bits |
| `none` | yes | yes | yes | reads what any runner stored |

* `docker`: on Linux, install [Docker Engine](https://docs.docker.com/engine/install/) (with its `buildx` plugin), or point `$DOCKER_HOST` at a remote one. On macOS and Windows, install [Docker Desktop](https://docs.docker.com/desktop/) (on Windows, with its WSL 2 backend).
* `podman`: see [Podman's installation guide](https://podman.io/docs/installation): a distribution package on Linux; on macOS and Windows, Podman Desktop or `podman machine init && podman machine start`. Also put BuildKit's [`buildctl`](https://github.com/moby/buildkit/releases) on `$PATH` (e.g. `podman run --rm --entrypoint=cat docker.io/moby/buildkit /usr/bin/buildctl >~/.local/bin/buildctl && chmod +x ~/.local/bin/buildctl`): Podman's own builds (Buildah's) aren't BuildKit's, so builds run on BuildKit, in a podman container.
* `bwrap`: install [bubblewrap](https://github.com/containers/bubblewrap) 0.10 or later from your distribution (e.g. `apt install bubblewrap`: Debian 13 has it, Ubuntu 24.04's is too old), along with `tar` and `git`. It needs unprivileged user namespaces: on Ubuntu 23.10+, [AppArmor restricts them](https://ubuntu.com/blog/ubuntu-23-10-restricted-unprivileged-user-namespaces). Works within WSL 2 too.
* `nix`: install [Nix](https://nixos.org/download/) as a multi-user (daemon) install, on Linux or WSL 2, or your distribution's package (e.g. Debian's `nix-setup-systemd`, then join the `nix-users` group). Keep its sandbox on (the default on Linux). Nix fetches everything else (bubblewrap, a C toolchain) from a pinned nixpkgs. OS packages get pinned with bubblewrap: `bwrap` from `$PATH`, else that pinned nixpkgs'.

Minimum requirements:
* `Ubuntu 22.04`
* `buildkit 0.12.0`
* `github.com/docker/buildx v0.11.2`
* `rust 1.33`

## Usage

```shell
# Usage:
  cargo green supergreen setup                                   Create required symlinks
  cargo green supergreen env [--manifest-path PATH] [ENV ...]    Show used values
  cargo green supergreen doc [--manifest-path PATH] [ENV ...]    Documentation of said values
  cargo green supergreen show-rust-base [--manifest-path PATH]   Show base stage in use
  cargo green update
  cargo green clean
  cargo green fetch                                              Pulls images and crates
  cargo green supergreen push                                    Push cache image (all tags)
  cargo green supergreen builder [ { recreate | rm } --clean ]   Manage local/remote builder
  [BUILDX_BUILDER=NAME] cargo green supergreen builder create    Create a builder
  cargo green supergreen doctor                                  Diagnose setup, runners, dirs and builder
  cargo green supergreen -h | --help
  cargo green supergreen -V | --version
  cargo green ...any cargo subcommand...

# Try:
  cargo clean # Start from a clean slate
  cargo green build
  cargo green supergreen env CARGOGREEN_BASE_IMAGE 2>/dev/null
  cargo green supergreen help
  { cargo green supergreen setup 2>/dev/null || true; } | sudo /bin/sh -xe
  cargo green supergreen doctor

# Suggestion:
  alias cargo='cargo green'
  # Now try, within your project:
  cargo fetch
  cargo test
```


## How it works

This encapsulates the compilation of Rust programs using Docker's build engine. In other words: this `cargo` plugin registers a `rustc` wrapper that calls to BuildKit to build crates and the execution of their build scripts.

These builds use OCI images pinned to the local Rust installation version, eventually producing a single (huge) Containerfile that can then be shared around and built with eg. `docker build -o=. https://host.my/tiny/binary.Dockerfile`.

Builds reproducibility or hermeticity is guaranteed via:
* Every image is locked by its digest (`@sha256:..`)
* Target directory paths are renamed `/target/..`
* `$CARGO_HOME` has to get linked to the one used inside the image (`/usr/local/cargo`): `sudo ln -s ~/.cargo /usr/local/cargo`
* `git` dependencies are pinned to their commit hash
* Produced files timestamps' are rewritten to some fixed epoch (`SOURCE_DATE_EPOCH`)

Switching from `cargo build` to `cargo green build` requires a `cargo clean` because of the additional work `cargo-green` does.
Running `cargo build` after `cargo green build` works normally though: the same files are produced.

## Remote execution

Say you have a bigger machine in your `~/.ssh/config` called `extra-oomph`:

```shell
DOCKER_HOST=ssh://extra-oomph cargo green test
```

This will compile the tests on the remote machine and run then locally.
TODO: also run tests remotely, like `cross` does: <https://github.com/cross-rs/cross/blob/49cd054de9b832dfc11a4895c72b0aef533b5c6a/README.md#supported-targets>

For more knobs to tune, see also:
* [`$BUILDX_BUILDER`](#buildx_builder)
* [`$CARGOGREEN_BUILDER_IMAGE`](#cargogreen_builder_image)


## Caching

Share your build cache with your team and CI, never feel cold starts!

```toml
[package.metadata.green]
cache-images = [ "docker-image://my.org/team/my-project", "docker-image://ghcr.io/me/fork" ]
cache-from-images = [ "docker-image://some.org/global/cache" ]
```

For the best cache hits, pass `--locked` to `cargo green install` (before Rust 1.100): it then builds the dependencies of the crate's packaged `Cargo.lock`, the same ones everyone else builds. Without it, `cargo install` ignores that file and picks the latest versions anew, crates no cache holds yet.

`cargo green install` builds in a dir of `$TMPDIR` named after its arguments (unless given `--target-dir` or `$CARGO_TARGET_DIR`), removed once installed: like `cargo install`'s own. One that failed stays, for the same command to pick up from.


## Working offline

Fetch while online, then build with `--offline` (or `--frozen`):

```shell
cargo green fetch
cargo green fetch --target aarch64-unknown-linux-gnu
cargo green build --target aarch64-unknown-linux-gnu --offline
```

Besides your dependencies (from eg. `crates.io` or `git`), `fetch` pulls the base stage builds start from.

**Note:** when cross compiling, each target has a base stage of its own, with that target's `std`. `fetch` only pulls those of the targets given as `--target`, `--config build.target=…` or `$CARGO_BUILD_TARGET`, not of those set in config files' `build.target` nor through aliases. The first build for such a target makes its base, which needs the network. `cargo green supergreen show-rust-base` only knows of the host's base.

Crate compilations and build scripts run without network access whether or not you're offline. To change that see [`$CARGOGREEN_PKG_<expr>_NETWORK`](#cargogreen_pkg_expr_network).


## Security

Building a crate runs code: build scripts and procedural macros, yours and your dependencies'. `cargo` runs it as you, with your files, your secrets and your network. `cargo green` wraps `rustc` calls and build scripts in a runner (eg. BuildKit containers) instead:

* **No network** (`RUN --network=none`), so eg. build scripts can never reach the Internet. See: [`$CARGOGREEN_PKG_<expr>_NETWORK`](#cargogreen_pkg_expr_network).
* **A constrained filesystem:** a sandbox holds the toolchain and what its step mounts, not your home directory or your SSH keys. Of your environment variables it only reads Cargo's and `rustc`'s (not those of registries, such as tokens), proxy settings and [`set-envs`](#cargogreen_set_envs).
* **Read-only sources:** what a build writes in its sandbox doesn't reach your sources, your `$CARGO_HOME` nor your toolchain. Only its outputs come back, to the target directory. Moreover, with `cargo green`'s runner no build script can modify another crate's sources. See: [`$CARGOGREEN_PKG_<expr>_WRITABLE`](#cargogreen_pkg_expr_writable).
* **Only files of your machine get watched:** cargo reruns a build script when a file it names (`cargo::rerun-if-changed=PATH`) changes. Files only the sandbox has (eg. `/usr/share/wayland-protocols/...` from an [added](#cargogreen_add_apt) OS package) are not passed on to `cargo`, which would never find them and so rebuild every time. Changing the base image or the list of OS packages changes the recipe, which reruns that build script instead.
* **Hermetic and reproducible builds:** the base and BuildKit frontend images are locked to digests, the toolchain's components, crate archives and Debian packages are checked against their SHA256, git dependencies are added at their locked commit and timestamps are fixed. Builds are written down as a Containerfile you can read and replay, see [`$CARGOGREEN_FINAL_PATH`](#cargogreen_final_path).

This takes the sting out of **common software supply chain attacks**, where a compromised or typosquatted package acts as soon as it gets built: **reading credentials**, sending them out, downloading a payload, persisting on your machine or **tampering** with other packages.

*It does not protect against everything:*

* What you run isn't sandboxed: `cargo green run`, `test` and `bench` execute what was built, malicious code included.
* `rustdoc` (`cargo doc`, doctests) and `clippy-driver` (`cargo clippy`) run on your machine, along with the procedural macros they expand.
* A local crate's sandbox sees what `cargo package --list` gives for its package, files you don't commit included, and the workspace root's own files (see [local packages](#cargogreen_runner)).
* A project's own `[package.metadata.green]` is trusted: it can pick the base image, add OS packages and grant network access. Read it before building a project you didn't write.
* OS packages ([`add`](#cargogreen_add_apt)) only get pinned on Debian images. On others, or when pinning them fails (with a warning), base stages install whatever is current, with network access: unless some ask for an exact version (`name(=1.2)`), then builds fail. Whatever a dependency granted network access downloads isn't locked.
* Cached results are trusted: only use caches that people you trust can write.
* These are containers, not virtual machines: the kernel is shared.
* `$CARGOGREEN_RUNNER=none` is **not** a way to avoid running foreign code. It only reuses what earlier containerized builds stored: everything else is compiled and run on your machine, without any sandbox.


## Configuration

Tune the behavior of `cargo-green` either through environment variables or via the package's `green` metadata section.

```toml
[package]
name = "my-crate"
# ...

[package.metadata.green]
registry-mirrors = [ "mirror.gcr.io", "public.ecr.aws/docker" ] # Default values
```

A package can inherit settings from its workspace's `[workspace.metadata.green]`, the way `cargo` members [inherit](https://doc.rust-lang.org/cargo/reference/workspaces.html#the-package-table) from their workspace: each setting saying `workspace = true` gets the workspace's, nothing else does.
```toml
[workspace.metadata.green]
components = [ "rust-src" ]
add.apt = [ "libpq-dev" ]
[workspace.metadata.green.pkg.openssl-sys]
network = true

[package.metadata.green]
components.workspace = true # Gets [ "rust-src" ]
add.apt.workspace = true
[package.metadata.green.pkg.openssl-sys]
workspace = true
```
What gets inherited is used as is, but for tables: keys written along `workspace = true` replace theirs, eg. `openssl-sys = { workspace = true, network = false }`. Lists can't be added to (unlike with [dependencies](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html#inheriting-a-dependency-from-a-workspace)' `features`). `[package.metadata.green]` having only `workspace = true` inherits it all. That package is the one `cargo` is pointed at: the workspace's root, or that of `--manifest-path`. As with `cargo`, `[workspace.metadata.green]` applies to nothing by itself: a virtual manifest (without `[package]`) has no settings.

Environment variables that are prefixed with `$CARGOGREEN_` override TOML settings.

```shell
export CARGOGREEN_REGISTRY_MIRRORS=mirror.gcr.io
cargo green build
```

As `cargo` does, unknown keys only get warned about (`unused manifest key`): settings of newer versions don't fail older ones.

### `$CARGOGREEN_LOG_PATH`

Path to a text file to write logs.

*Use by setting this environment variable (no `Cargo.toml` setting):*
```shell
export CARGOGREEN_LOG_PATH="/tmp/my-logs.txt"
# This needs to be set: nothing is logged by default
export CARGOGREEN_LOG="info"
```

### `$CARGOGREEN_LOG`

Filter logs. Equivalent to `$RUST_LOG` (and doesn't conflict with `cargo`'s).

By default, writes logs under [`/tmp`](https://doc.rust-lang.org/stable/std/env/fn.temp_dir.html).

See <https://docs.rs/env_logger/#enabling-logging>

*Use by setting this environment variable (no `Cargo.toml` setting):*
```shell
export CARGOGREEN_LOG="trace,cargo_green::build=info"
```

### `$CARGOGREEN_LOG_STYLE`

Style logs. Equivalent to `$RUST_LOG_STYLE`.

See <https://docs.rs/env_logger/#disabling-colors>

*Use by setting this environment variable (no `Cargo.toml` setting):*
```shell
export CARGOGREEN_LOG_STYLE="never"
```

### `$CARGOGREEN_RUNNER`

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

### `$BUILDX_BUILDER`

Sets which BuildKit builder to use, through `$BUILDX_BUILDER`.

See <https://docs.docker.com/build/building/variables/#buildx_builder>

A builder is what actually runs BuildKit, and so what runs each crate's compilation. `cargo green` either manages one for you, or uses the one you pick:

| `$BUILDX_BUILDER` | Builder used | Managed by `cargo green` |
|---|---|---|
| unset, or `"supergreen"` | the *managed* builder (named after where it runs, see below) | yes |
| `""` (empty) | none picked: `docker build`'s, ie. the daemon's own `default` builder (or, after `docker buildx install`, buildx's current one, see `docker buildx use`) | no |
| any other name | that existing builder, as is (an error if it does not exist) | no |

**The managed builder**

`cargo green` takes care of this builder so that you don't have to:
* it is created when missing, with the [`docker-container` driver](https://docs.docker.com/build/builders/drivers/docker-container/) running `$CARGOGREEN_BUILDER_IMAGE` (which defaults to the latest `moby/buildkit` image)
* it is re-created when it does not run `$CARGOGREEN_BUILDER_IMAGE`, when it runs a BuildKit older than the latest release `cargo green` knows of, or when it points at another endpoint than its daemon's (e.g. not at the connection pool, see below). Re-creating first tries to keep the builder's state (its build cache), with `docker buildx rm --keep-state`.

Where it runs depends on which daemon is configured, checked in this order:
1. [`$BUILDKIT_HOST`](https://docs.docker.com/build/building/variables/#buildkit_host) (e.g. `ssh://host`, `tcp://host:1234`, `unix:///run/buildkit/buildkitd.sock`): builds go straight to that BuildKit daemon, through a [`remote` driver](https://docs.docker.com/build/builders/drivers/remote/) builder named `"supergreen-buildkit-<address>"`. No container gets created there, so `$CARGOGREEN_BUILDER_IMAGE` cannot apply, and re-creating that builder does not upgrade the daemon.
1. [`$DOCKER_HOST`](https://docs.docker.com/reference/cli/docker/#environment-variables) (e.g. `ssh://host`, `tcp://host:2376`, `unix:///run/user/1000/docker.sock`): the builder's container runs on that docker daemon, and is named after its address (e.g. `"supergreen-<host>"`). The default `unix:///var/run/docker.sock` counts as local (the builder is then just `"supergreen"`).
1. A [docker context](https://docs.docker.com/engine/manage-resources/contexts/), from [`$DOCKER_CONTEXT`](https://docs.docker.com/reference/cli/docker/#environment-variables) or `docker context use`, whose daemon is on an `ssh://` or `tcp://` host: this is the same as setting `$DOCKER_HOST` to that address (along with the context's TLS settings).
1. Otherwise: the builder runs on the local docker daemon and is named `"supergreen"`.

Each daemon thus gets a builder of its own, and switching between daemons does not re-create builders back and forth.

**Remote daemons and the connection pool**

Builds talking to an `ssh://` or `tcp://` daemon open many connections: at least one per crate. With the `docker` runner, `cargo green` pools these so the whole build only pays for a few handshakes:
* `ssh://` uses your `ssh` command and so your `~/.ssh/config` (aliases, `ProxyJump`, `IdentityFile`, ...). Use an `ssh-agent` (or a key without a passphrase): a few connections get opened, and each would prompt otherwise.
* `$DOCKER_HOST=tcp://…` reads [`$DOCKER_TLS_VERIFY`](https://docs.docker.com/reference/cli/docker/#environment-variables) and [`$DOCKER_CERT_PATH`](https://docs.docker.com/reference/cli/docker/#environment-variables) the way `docker` does ([`$DOCKER_TLS`](https://docs.docker.com/reference/cli/docker/#environment-variables) alone, ie. without verification, is unsupported). See [protecting the daemon socket with TLS](https://docs.docker.com/engine/security/protect-access/#use-tls-https-to-protect-the-docker-daemon-socket). `$BUILDKIT_HOST=tcp://…` reads [`$CARGOGREEN_BUILDKIT_TLSDIR`](#cargogreen_buildkit_tlsdir).
* The pool is a local socket that only exists while `cargo green` runs. The managed builder points at it, so outside of `cargo green`, `docker buildx ls` shows that builder as erroring: this is expected.
* Without a remote daemon (no `$DOCKER_HOST`, `$BUILDKIT_HOST` nor remote docker context), there is no pool: builds are local.

Remote podman ([`$CONTAINER_HOST`](https://docs.podman.io/en/latest/markdown/podman.1.html#environment-variables), [`$CONTAINER_CONNECTION`](https://docs.podman.io/en/latest/markdown/podman.1.html#environment-variables)) is not supported yet: with the `podman` runner, builds run locally.

**Picking your own builder**

Set `$BUILDX_BUILDER` to the name of a builder you created to have builds run there. `cargo green` then never creates, re-creates nor upgrades it:
* when it does not run `$CARGOGREEN_BUILDER_IMAGE`, that is an error
* when its BuildKit is outdated, a warning shows how to re-create it yourself

`BUILDX_BUILDER=mine cargo green supergreen builder create` creates a builder set up like the managed one, with a data dir (so a build cache) of its own. Without `$BUILDX_BUILDER`, this creates the managed builder.

For instance, to build on a remote docker daemon with a builder of your own:
```shell
# once: create the builder on that daemon, and start it
docker buildx create --name mine --driver docker-container --bootstrap ssh://me@host

# then, each time:
DOCKER_HOST=ssh://me@host BUILDX_BUILDER=mine cargo green build
```
* Without `--driver`, `docker buildx create … ssh://host` makes a [`remote` driver](https://docs.docker.com/build/builders/drivers/remote/) builder: it expects a bare BuildKit daemon on `host`, and builds then fail with `context deadline exceeded` when there is none.
* Without `--bootstrap`, a builder only gets its container (and its BuildKit version) once started: until then, `cargo green` cannot inspect it and its BuildKit shows as outdated. `docker buildx inspect --bootstrap mine` starts it.
* Nothing gets (re-)created on the remote daemon for you, as noted above.

Builds with your builder go through the connection pool (see above) when all of these hold:
* `$DOCKER_HOST` (or a docker context) points at an `ssh://` or `tcp://` daemon, with the `docker` runner
* your builder was created on that same daemon: the address it was created with (or the docker context it was created on) names the same user, host, port and socket path. These are compared by name, not resolved: `ssh://host` and `ssh://me@host` are told apart, and so are `tcp://localhost:2375` and `tcp://127.0.0.1:2375`, even when both reach the same daemon.
* it uses the `docker-container` (or `docker`) driver

Otherwise your builder still works, but without pooling: each build opens its own connections. A warning says so when your builder is not on `$DOCKER_HOST`'s daemon, which includes a builder created with another name for that daemon. Better point `$DOCKER_HOST` at your builder's daemon anyway: `cargo green` also uses it to inspect your builder.

How this works: buildx dials a builder at the address recorded when it was created, ignoring `$DOCKER_HOST`. So `cargo green` gives docker calls a private `$BUILDX_CONFIG`: a copy of buildx's state directory (`$BUILDX_CONFIG`, else `$DOCKER_CONFIG/buildx`) made of links to the real one, except for builders on the pooled daemon, whose copies point at the pool's socket. Your builders' definitions and their containers stay untouched (the pool reaches the same daemon), and that copy is removed when `cargo green` exits.

With `$BUILDX_BUILDER=""`, the same applies to buildx's current builder, when `docker buildx install` made `docker build` use it.

`$BUILDKIT_HOST` only ever selects the managed builder: buildx does not read `$BUILDKIT_HOST`, so setting it along with a non-empty `$BUILDX_BUILDER` (even `"supergreen"`) is an error.

**Other unsupported combinations**

These are errors:
* `$CARGOGREEN_BUILDER_IMAGE` with `$BUILDX_BUILDER=""` (no builder to run that image)
* both `$BUILDKIT_HOST` and `$DOCKER_HOST` (a `remote` builder does not use `$DOCKER_HOST`)

See also
* `$DOCKER_HOST`, `$DOCKER_CONTEXT`, `$DOCKER_CONFIG`, `$DOCKER_TLS`, `$DOCKER_TLS_VERIFY`, `$DOCKER_CERT_PATH`: <https://docs.docker.com/reference/cli/docker/#environment-variables>
* Docker over TLS (`$DOCKER_TLS_VERIFY`, `$DOCKER_CERT_PATH`): <https://docs.docker.com/engine/security/protect-access/#use-tls-https-to-protect-the-docker-daemon-socket>
* Docker contexts: <https://docs.docker.com/engine/manage-resources/contexts/>
* `$BUILDKIT_HOST`: <https://docs.docker.com/build/building/variables/#buildkit_host>
* `$CONTAINER_HOST`, `$CONTAINER_CONNECTION`: <https://docs.podman.io/en/latest/markdown/podman.1.html#environment-variables>

### `$CARGOGREEN_BUILDER_IMAGE`

Sets which BuildKit builder version to use.

See <https://docs.docker.com/build/builders/>

*Use by setting this environment variable (no `Cargo.toml` setting):*
```shell
export CARGOGREEN_BUILDER_IMAGE="docker-image://docker.io/moby/buildkit:latest"
```

### `$CARGOGREEN_BUILDKIT_TLSDIR`

TLS settings to reach a `$BUILDKIT_HOST=tcp://…` daemon: a directory with `ca.pem` (and maybe `cert.pem` & `key.pem`), or `ca.crt` (and maybe `tls.crt` & `tls.key`). Read like `buildctl --tlsdir`.

The daemon's name to verify is the host in `$BUILDKIT_HOST`. Setting this without `$BUILDKIT_HOST=tcp://…` is an error.

See <https://docs.docker.com/build/builders/drivers/remote/>

*Use by setting this environment variable (no `Cargo.toml` setting):*
```shell
export CARGOGREEN_BUILDKIT_TLSDIR="$HOME/.config/buildkit/certs"
```

### `$CARGOGREEN_SYNTAX_IMAGE`

Sets which BuildKit frontend syntax to use.

See <https://docs.docker.com/build/buildkit/frontend/#stable-channel>

*Use by setting this environment variable (no `Cargo.toml` setting):*
```shell
export CARGOGREEN_SYNTAX_IMAGE="docker-image://docker.io/docker/dockerfile:1"
```

### `$CARGOGREEN_REGISTRY_MIRRORS`

Registry mirrors for Docker Hub (docker.io). Defaults to GCP & AWS mirrors.

BuildKit pulls through them, and so does runner `bwrap`: in order, then from Docker Hub itself.

See <https://docs.docker.com/build/buildkit/configure/#registry-mirror>

Namely hosts with maybe a port and a path:
* `dockerhub.timeweb.cloud`
* `dockerhub1.beget.com`
* `localhost:5000`
* `mirror.gcr.io`
* `public.ecr.aws/docker`

```toml
registry-mirrors = [ "mirror.gcr.io", "public.ecr.aws/docker" ]
```

*This environment variable takes precedence over any `Cargo.toml` settings:*
```shell
# Note: values here are comma-separated.
export CARGOGREEN_REGISTRY_MIRRORS="mirror.gcr.io,public.ecr.aws/docker"
```

### `$CARGOGREEN_CACHE_IMAGES`

Both read and write cached data to and from image registries

Exactly a combination of [Cache::from_images] and [Cache::to_images].

See
* `type=registry` at <https://docs.docker.com/build/cache/backends/>
* and <https://docs.docker.com/build/cache/backends/registry/>

```toml
cache-images = [ "docker-image://my.org/team/my-project", "docker-image://some.org/global/cache" ]
```

*This environment variable takes precedence over any `Cargo.toml` settings:*
```shell
# Note: values here are comma-separated.
export CARGOGREEN_CACHE_IMAGES="docker-image://my.org/team/my-project,docker-image://some.org/global/cache"
```

### `$CARGOGREEN_CACHE_FROM_IMAGES`

Read cached data from image registries

See also [Cache::images] and [Cache::to_images].

```toml
cache-from-images = [ "docker-image://my.org/team/my-project-in-ci", "docker-image://some.org/global/cache" ]
```

*This environment variable takes precedence over any `Cargo.toml` settings:*
```shell
# Note: values here are comma-separated.
export CARGOGREEN_CACHE_FROM_IMAGES="docker-image://my.org/team/my-project-in-ci,docker-image://some.org/global/cache"
```

### `$CARGOGREEN_CACHE_TO_IMAGES`

Write cached data to image registries

Note that errors caused by failed cache exports are not ignored.

See also [Cache::images] and [Cache::from_images].

```toml
cache-to-images = [ "docker-image://my.org/team/my-fork" ]
```

*This environment variable takes precedence over any `Cargo.toml` settings:*
```shell
# Note: values here are comma-separated.
export CARGOGREEN_CACHE_TO_IMAGES="docker-image://my.org/team/my-fork"
```

### `$CARGOGREEN_FINAL_PATH`

Write final containerfile to given path. Its directory must exist and the path be writable: this is checked on startup.

Helps e.g. create a containerfile of e.g. a binary to use for best caching of dependencies.

It is written once `cargo` is done, and builds what the packages worked on built (eg. all the binaries `cargo green install` installs, not their library): its final stage holds all of them, in the natural order of their names, case aside (eg. `bin2` before `bin10`). A build where every crate was fresh leaves it as it was.

*Use by setting this environment variable (no `Cargo.toml` setting):*
```shell
export CARGOGREEN_FINAL_PATH="$PWD/my-bin@1.0.0.Dockerfile"
```

### `$CARGOGREEN_BASE_IMAGE`

Sets the base as an image URL, with scheme: `docker-image://`.

On top of this, the toolchain gets installed, without network nor `rustup`: its components' archives get `ADD`ed by checksum and unpacked by BuildKit, then copied into place as [rustup](https://rustup.rs/) would. Their checksums come from your own manifest rustup installed locally. Should that fail, so does `cargo green`.
This toolchain is picked by your local Rust installation or through `cargo +toolchain ..`.

To download toolchains from a mirror, set `$RUSTUP_DIST_SERVER` as you would for rustup (eg. `export RUSTUP_DIST_SERVER=https://rsproxy.cn`). This is cache safe: archives are cached by their checksum, not by where they came from, so builds with and without a mirror share their cache. And checksums still come from your local rustup, so a mirror can't change what gets installed.

If needing additional envs to be passed to rustc or build script, set them in the base image.

See also:
* `components`
* `add`

```toml
base-image = "docker-image://docker.io/library/debian:trixie-slim"
```

For remote builds, make sure this image is accessible non-locally.
```shell
export CARGOGREEN_BASE_IMAGE=docker-image://my_ubuntu_with_libs_and_envs
DOCKER_HOST=ssh://my-remote-builder docker buildx build -t my_ubuntu_with_libs_and_envs - <<EOF
FROM ubuntu:latest@sha256:c4a8d5503dfb2a3eb8ab5f807da5bc69a85730fb49b5cfca2330194ebcc41c7b
RUN set -eux && apt update && apt install -y libpq-dev libssl3
ENV KEY=value
EOF
```

*This environment variable takes precedence over any `Cargo.toml` settings:*
```shell
export CARGOGREEN_BASE_IMAGE="docker-image://docker.io/library/debian:trixie-slim"
```

### `$CARGOGREEN_SET_ENVS`

Pass environment variables through to build runner.

May be useful if a build script exported some vars that a package then reads.
See also:
* `packages`

See about `$GIT_AUTH_TOKEN`: <https://docs.docker.com/build/building/secrets/#git-authentication-for-remote-contexts>

NOTE: this doesn't (yet) accumulate dependencies' set-envs values!
Meaning only the top-level crate's setting is used, for all crates/dependencies.

Listed variables are set for every crate built, dependencies included (not just the primary package).
Each one that is set is passed as is, even when empty. Unset ones are not passed.
FIXME: find a more fine-grained way to set these to save on caching!

WARNING: values are written as-is into the generated Containerfiles, so they end up wherever these go:
`$CARGOGREEN_FINAL_PATH`, BuildKit's build history & cache, and any cache image pushed to a registry.
They are also part of cache keys: a changing value rebuilds every crate.
Do not pass secrets this way. (Logs only show the first few characters of values not known to be harmless.)

```toml
set-envs = [ "GIT_AUTH_TOKEN", "TYPENUM_BUILD_CONSTS", "TYPENUM_BUILD_OP" ]
```

*This environment variable takes precedence over any `Cargo.toml` settings:*
```shell
# Note: values here are comma-separated.
export CARGOGREEN_SET_ENVS="GIT_AUTH_TOKEN,TYPENUM_BUILD_CONSTS,TYPENUM_BUILD_OP"
```

### `$CARGOGREEN_PKG_<expr>`

Settings for some packages only, each about the packages a [crate version expression](#crate-version-expressions) matches. The way `cargo` [overrides profiles](https://doc.rust-lang.org/cargo/reference/profiles.html#overrides) for some packages.

Such a variable sets one setting, named the way `cargo` names its own: `$CARGOGREEN_PKG_` then the package name uppercased and having `-` translated to `_`. Then maybe a version, `.` translated to `_`: an `@`-expression without pre-release. Then the setting's name, the same way (eg. `_NETWORK`, `_WRITABLE`). Requirements (`:`-expressions) have no such names: write those in `Cargo.toml`.

Note that names get matched against each package, never parsed: `$CARGOGREEN_PKG_X86_64_NETWORK` is about all versions of `x86_64` and also about `x86@64`.

A variable wins over any `Cargo.toml` setting, the most precise variable first: `$CARGOGREEN_PKG_A_1_4_NETWORK` over `$CARGOGREEN_PKG_A_1_NETWORK`.

#### `$CARGOGREEN_PKG_<expr>_NETWORK`

By default, neither `rustc` calls nor build script runs have access to the network. `network = true` grants it to a package: while compiling it and running its build script.

```toml
[package.metadata.green.pkg.openssl-sys]
network = true
[package.metadata.green.pkg.'zipsign-api@0.1.5']
network = true
[package.metadata.green.pkg.'something_else@0.11']
network = true
[package.metadata.green.pkg.'something_else@1']
network = false
```

*These environment variables take precedence over any `Cargo.toml` settings:*
```shell
export CARGOGREEN_PKG_OPENSSL_SYS_NETWORK=true
export CARGOGREEN_PKG_ZIPSIGN_API_0_1_5_NETWORK=true
export CARGOGREEN_PKG_SOMETHING_ELSE_0_11_NETWORK=true ; export CARGOGREEN_PKG_SOMETHING_ELSE_1_NETWORK=false
```

#### `$CARGOGREEN_PKG_<expr>_WRITABLE`

By default, crates sources are read-only for `rustc` calls, and what a build script writes into its own gets thrown away once it is done. `writable = true` lets a package keep what it writes into its own sources (eg. a build script running `npm install`), as `cargo` would: what its build script writes there is then accessible at compilation. Compiling it may then write into its sources and its build script's `$OUT_DIR` (eg. tauri's `generate_context!`), though that gets thrown away once done. What gets written never reaches your sources nor your `$CARGO_HOME`.

```toml
[package.metadata.green.pkg.librqbit]
writable = true
```

*This environment variable takes precedence over any `Cargo.toml` settings:*
```shell
export CARGOGREEN_PKG_LIBRQBIT_WRITABLE=true
```

### `$CARGOGREEN_COMPONENTS`

Adds the given components to the base image's toolchain.

If the host's toolchain has `rust-src` or `rustc-dev`, they get added too, as they change what `rustc` builds:
* `rust-src`: `rustc` then writes where std's sources are into what it builds
* `rustc-dev`: `rustc_private` crates need it

See <https://rust-lang.github.io/rustup/concepts/components.html>

```toml
[package.metadata.green]
components = [ "rust-src", "llvm-tools-preview" ]
```

*This environment variable takes precedence over any `Cargo.toml` settings:*
```shell
# Note: values here are comma-separated.
export CARGOGREEN_COMPONENTS="rust-src,llvm-tools-preview"
```

### `$CARGOGREEN_ADD_APT`

Adds OS packages to the base image with `apt install`.

These, and the packages every base installs (`ca-certificates gcc libc6-dev`), get pinned: on Debian images (which say which [snapshot](https://snapshot.debian.org) of the Debian archive they were made from), a build resolves them once against that snapshot and lists each `.deb`'s URL and SHA256. Bases then `ADD --checksum` these and install them without network: the same files anywhere, any time. There is nothing to commit: the (locked) base image decides which packages these are. `~/.cache/cargo-green/debs/` keeps these lists only to save time. Security updates published since the base image come with a newer base image. On other images, or when resolving fails, apt installs whatever is current (with a warning). Except when some packages ask for an exact version (e.g. `libssl-dev(=3.5.5-1~deb13u2)`) and resolving fails (e.g. that version isn't in the image's snapshot): then builds fail, rather than install something else.

Supported syntax:
* `libssl-dev`
* `libssl-dev(>=3.5)`
* `libssl-dev(=3.5.5-1~deb13u2)` *is the encouraged usage for better build cache hits*
* `libssl-dev=3.5.5-1~deb13u2`, as `apt-get install` takes it, is refused: `apt-get satisfy` only takes dependencies' syntax

See also:
* `add.apk`
* `base-image`

```toml
[package.metadata.green]
add.apt = [ "libpq-dev", "pkg-config" ]
```

*This environment variable takes precedence over any `Cargo.toml` settings:*
```shell
# Note: values here are comma-separated.
export CARGOGREEN_ADD_APT="libpq-dev,pkg-config"

# Inspect the resulting base stage with:
cargo green supergreen show-rust-base 2>/dev/null
```

### `$CARGOGREEN_ADD_APK`

Adds OS packages to the base image with `apk add`.

See also:
* `add.apt`
* `base-image`

```toml
add.apk = [ "libpq-dev", "pkgconf" ]
```

*This environment variable takes precedence over any `Cargo.toml` settings:*
```shell
# Note: values here are comma-separated.
export CARGOGREEN_ADD_APK="libpq-dev,pkg-conf"

# Inspect the resulting base stage with:
cargo green supergreen show-rust-base 2>/dev/null
```

### `$CARGOGREEN_EXPERIMENT`

A comma-separated list of names of features to activate.

A name that does not match exactly is ignored, with a warning.

With experiments on other than `buildscriptsources`, `cachebuildkit`, `compactcontexts`,
`compactfolder`, `compactimages`, `finalpathcomments`, `finalpathnonprimary` and `rerunsfail`
(and `nixcrates`, `packagelistfallback` and `unpackedresults`), results are neither
reused nor stored: these may change what builds make (or check that they make the same), and results
would get reused without them.

When a Containerfile is too big for the runner (BuildKit's 16 MiB limits), or may be (from 3MiB on),
dependencies' stored results are handed to it instead of their recipes (as `unpackedresults` always
does). The `compact*` experiments hand them over in other ways, once it refused one as too big.
These hand stored results over, so they can't be on along with experiments that keep results from
being stored.

* `bitrepro`:
  - Make BuildKit's build cache bit-reproducible (as far as Containerfiles go):
    RUNs `touch` what they wrote to `$SOURCE_DATE_EPOCH`, and `rm` logs & caches.
  - When disabled: rely on cache keys being made of contents (not mtimes) & on
    the TAR exporter rewriting results' timestamps.
  - Results are bit-reproducible either way.

* `buildscriptsources`:
  - Mounts build scripts' dependencies' sources so build scripts that
    read a dependency's bundled files at execution time may find them
    (eg. <https://lib.rs/crates/protoc-bin-vendored> ships `protoc` binaries).
  - Results are kept: these mounts are part of the recipes they're named after.

* `cachebuildkit`:
  - Write BuildKit build cache to disk
  - Reuse it from disk

* `compactcontexts`:
  - Hand each result over as an image of its own. Not with other `compact*` experiments.

* `compactfolder`:
  - Unpack results on this host and hand them all over as one local build context. Along with
    `compactimages`: only those that can't be stacked.

* `compactimages`:
  - Group results into reusable images of many layers. Results mounted whole can't be stacked:
    they are handed over one by one, unless `compactfolder` is on too. Images only cost their first
    time, and the local context then has little to send again.

* `finalpathcomments`:
  - Write final containerfile on every rustc call.
  - Contains internal debugging structs: as commented TOML
  - Helps e.g. debug builds failing too early.

* `finalpathnonprimary`:
  - Write final containerfile on every rustc call.
  - Perfect format to share the file.
  - Helps e.g. debug builds failing too early.

* `incremental`:
  - Also wrap incremental compilation.
  - When disabled: `$CARGO_INCREMENTAL` is set to `0`, as incremental compilation passes
    `-Cincremental=<random path>`, making for different bits, busting cache.
  - See <https://doc.rust-lang.org/cargo/reference/config.html#buildincremental>

* `nixcrates`:
  - With the `nix` runner: build crates the way Nix projects do, to share them across projects.
  - Each crate is a derivation made only of its sources, its dependencies' derivations, the
    official toolchain and Nixpkgs' C toolchain (not of the base image): the same crate, with the
    same features and flags, gets the same store path in any project, so a binary cache
    (`nix copy`, Cachix, ...) serves it to all.
  - These store paths are kept from Nix's garbage collection (under `nix/gcroots/` in the cache
    directory), and results get named apart (`.nix.tar.zst`): what links isn't BuildKit's bits.
  - When disabled: bases are built whole, from their image's layers, when their OS packages
    get pinned: results are then the same bits as BuildKit's.

* `norewrite`:
  - Builds see the host's paths: the target dir, `$CARGO_HOME`, `$RUSTUP_HOME` and the workspace's,
    rather than `/target`, `/usr/local/cargo`, `/usr/local/rustup` and `/cargo-green`.
  - Results are neither reused nor stored: they are named as usual but hold the host's paths.
  - Helps find what makes builds differ: a crate built with and without a runner should then be
    the same, bit for bit (see `./hack/norewrite.sh`).

* `norwsources`:
  - Build scripts can't write into their crate's sources: these get mounted read-only.
  - Helps find the build scripts that write there: they fail.
  - When disabled: build scripts can write there, as on the host, but what they write gets
    thrown away once they're done. (`rustc`s that build scripts call may write temp files there.)
  - See [cargo#9455](https://github.com/rust-lang/cargo/issues/9455) about making them read-only.

* `packagelistfallback`:
  - A build of a local package that fails seeing only its own files (see [local packages](#cargogreen_runner))
    gets built again seeing all of the workspace (but what `.dockerignore` names), with a warning.
    Only what that second build says reaches `cargo`.
  - Rustc gets built again when it said it misses files (`No such file or directory`, `couldn't read`,
    `file not found for module`), build scripts on any failure.
  - The results of a package built that way are named after all of the workspace: edits anywhere
    in it rename them. Better list such files in the package.

* `repro`:
  - Try and test for builds hermeticity and reproducibility.
  - See <https://docs.docker.com/reference/cli/docker/buildx/build/#no-cache-filter>

* `rerunsfail`:
  - Fail instead of only warning when steps that should be in cache are ran again (eg. after BuildKit's GC).

* `unpackedresults`:
  - Always give dependencies' results (see below), not only when a Containerfile may be too big.
  - Reuse stored results without calling the runner, which then only builds crates that have none.
  - Only reuses a result made by the very recipe it would be built with (results are named after
    theirs): with only others (eg. an older `cargo-green`'s), it gets built again.
  - Give the runner the results of dependencies instead of their recipes: unpacked once into
    `$XDG_CACHE_HOME/cargo-green/unpacked`, handed over as one local build context. Without this
    experiment, that's only done for Containerfiles from 3MiB on (BuildKit can't take one over ~4MiB
    in), or once the runner refused one as too big.
  - The runner then never rebuilds what results hold (eg. after BuildKit's GC).
  - Cache keys stay those of the whole Containerfile, which the final path still gets.

*Use by setting this environment variable (no `Cargo.toml` setting):*
```shell
export CARGOGREEN_EXPERIMENT="finalpathnonprimary,repro"
```

### `$CARGOGREEN_TOML`

Settings as `[package.metadata.green]` holds them, for when there is no `Cargo.toml` to write them in. Such as when `cargo green install`-ing something that requires tedious settings.

Its value is either TOML (a document, or an inline table) or the path to a file of it. A value holding no `=` nor line breaks is a path.

These settings replace any of `Cargo.toml`: none of those get read when `$CARGOGREEN_TOML` is set. Nor can they inherit any (`workspace = true`). Setting this along any environment variable that overrides `Cargo.toml` settings (eg. `$CARGOGREEN_SET_ENVS` or some `$CARGOGREEN_PKG_<expr>_NETWORK`) is an error.

```shell
cat >settings.toml <<'TOML'
set-envs = [ "TYPENUM_BUILD_CONSTS" ]
add.apt = [ "libssl-dev=3.0.*" ]
[pkg.openssl-sys]
network = true
[pkg.'something_else:>=0.11, <1']
network = true
TOML
CARGOGREEN_TOML=settings.toml cargo green install some-cli

CARGOGREEN_TOML='{ pkg = { openssl-sys = { network = true } } }' cargo green install some-cli
```

## Crate version expressions

Entries under `[package.metadata.green.pkg]` allow some per-package settings using *version expressions*. See also:
* [`$CARGOGREEN_PKG_<expr>`](#cargogreen_pkg_expr)

An expression as in [package ID specs](https://doc.rust-lang.org/cargo/reference/pkgid-spec.html) is one of:
* `name`: all versions of that crate
* `name@version`: that version only, a partial one such as `1.4` being any `1.4.x`. As in [`[profile]` overrides](https://doc.rust-lang.org/cargo/reference/profiles.html#overrides)
* `name:requirement`: the versions matching that *requirement*

Requirements are the same as `cargo`'s, as written in [`[dependencies]`](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html#version-requirement-syntax):
* `name:>=1.2`, `name:<1.5` or `name:>=1.2, <1.5`: comparisons comma (`,`) separated, all of which must hold
* `name:1.2.3`: `>=1.2.3, <2.0.0`
* `name:0.1.5`: `>=0.1.5, <0.2.0`
* `name:~1.2.3`: `>=1.2.3, <1.3.0`
* Note that pre-releases only match requirements naming one, such as `name:>=1.0.0-alpha`

Each set of versions has one spelling. For instance write:
* `name@1.2.3`, not `name@=1.2.3` nor `name:=1.2.3`
* `name@1.2`, not `name:~1.2` nor `name:1.2.*`
* `name@1`, not `name:1`
* `name:1.2`, not `name:^1.2.0`
* `name:>=0.11, <1`, not `name:0, >=0.11`
* `name`, not `name:*` (the former also matches pre-releases)

A setting for some version wins over the crate's versionless one.
A setting for an `@`-specific version wins over a `:`-expression.
Note that `:`-expressions must not overlap.
Between `@`s, the most precise wins: `name@1.4.3` over `name@1.4`.

As environment variable names, see [`$CARGOGREEN_PKG_<expr>`](#cargogreen_pkg_expr).

A setting must match at least one crate from the lockfile (`cargo green update` only warns about those that don't).
Make sure your `Cargo.lock` is up to date as `cargo green` will not refresh it (unless asked to). So run e.g. `cargo generate-lockfile` first.

## Alternatives
In no particular order:
* **ipetkov**'s `crane`: [A Nix library for building cargo projects. Never build twice thanks to incremental artifact caching.](https://github.com/ipetkov/crane)
  * [crane.dev](https://crane.dev/)
  * `=>` Very complete! Relies on `nix` tools and language.
* **Mozilla**'s `sccache`: [sccache - Shared Compilation Cache](https://github.com/mozilla/sccache)
  * [Cargo Book ~ Build cache ~ Shared cache](https://doc.rust-lang.org/cargo/reference/build-cache.html#shared-cache)
  * [`sccache`'s Known Caveats](https://github.com/mozilla/sccache/tree/5d52f91da50fee9b48fa5f6db1f19bc149a7a0f2#known-caveats)
  * `=>` Relies on everyone having the same paths and doesn't cache all crate types.
* **garentyler**'s `distrustc`: [A Rust-compatible distcc implementation](https://github.com/garentyler/distrustc)
  * [`distcc`'s manpage](https://linux.die.net/man/1/distcc)
* **LukeMathWalker**'s `cargo-chef`: [A cargo-subcommand to speed up Rust Docker builds using Docker layer caching.](https://github.com/LukeMathWalker/cargo-chef)
  * [5x Faster Rust Docker Builds with cargo-chef](https://www.lpalmieri.com/posts/fast-rust-docker-builds/)
  * `=>` Relies on everyone having the same paths + cache isn't crate-granular.
* **Bazel**'s `rules_rust`: [Rules Rust](https://bazelbuild.github.io/rules_rust/)
  * [Building a Rust workspace with Bazel](https://www.tweag.io/blog/2023-07-27-building-rust-workspace-with-bazel/)
  * [Rust rules for Bazel](https://github.com/bazelbuild/rules_rust)
  * `=>` Replaces `cargo` with `bazel`.
* **sgeisler**'s `cargo-remote`: [cargo subcommand to compile rust projects remotely](https://github.com/sgeisler/cargo-remote)
  * [Building on a remote server](https://www.reddit.com/r/rust/comments/im7bb1/building_on_a_remote_server/)
  * `=>` Uses `rsync` and `ssh`; *seems unmaintained*.
* **Swatinem**'s `rust-cache`: [A GitHub Action that implements smart caching for rust/cargo projects](https://github.com/Swatinem/rust-cache)
  * `=>` A GitHub Action.
* **cross-rs**'s `cargo-cross`: [“Zero setup” cross compilation and “cross testing” of Rust crates](https://github.com/cross-rs/cross)
  * Look at all these (compilation + testing) [Supported targets](https://github.com/cross-rs/cross#supported-targets)!
  * Remote building and caching with [Data Volumes](https://github.com/cross-rs/cross/blob/main/docs/remote.md#data-volumes)
  * `=>` *seldomly* maintained but a lifesaver for cross compilation.
See also this article on what `cargo-green` does (perfect layering):
* [Better support of Docker layer caching in Cargo](https://hackmd.io/@kobzol/S17NS71bh)
  * [Exploring the problem of faster Cargo Docker builds](https://www.reddit.com/r/rust/comments/126xeyx/exploring_the_problem_of_faster_cargo_docker/)
  * [Another reddit discussion](https://www.reddit.com/r/rust/comments/126whnc/better_support_of_docker_layer_caching_in_cargo/)

## Origins
* PoC originally written in Bash: https://github.com/fenollp/buildxargs/blob/buildx/tryin.sh
* Initial blog post https://fenollp.github.io/faster-rust-builds-docker_host
