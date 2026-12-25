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

