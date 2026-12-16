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

