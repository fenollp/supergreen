Fetch while online, then build with `--offline` (or `--frozen`):

```shell
cargo green fetch
cargo green fetch --target aarch64-unknown-linux-gnu
cargo green build --target aarch64-unknown-linux-gnu --offline
```

Besides your dependencies (from eg. `crates.io` or `git`), `fetch` pulls the base stage builds start from. Git dependencies aren't pulled ahead of time: building them the first time needs the network.

**Note:** when cross compiling, each target has a base stage of its own, with that target's `std`. `fetch` only pulls those of the targets given as `--target`, `--config build.target=…` or `$CARGO_BUILD_TARGET`, not of those set in config files' `build.target` nor through aliases. The first build for such a target makes its base, which needs the network. `cargo green supergreen show-rust-base` only knows of the host's base.

Crate compilations and build scripts run without network access whether or not you're offline. To change that see [`$CARGOGREEN_DEPS_NETWORK`](#cargogreen_deps_network).


