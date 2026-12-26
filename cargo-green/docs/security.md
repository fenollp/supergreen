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


