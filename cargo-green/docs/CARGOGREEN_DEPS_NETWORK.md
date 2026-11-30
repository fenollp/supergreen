By default, neither `rustc` calls nor build script runs have access to the network. This setting grants it to some dependencies.
A grant covers both compiling the package and running its build script.

It takes [crate version expressions](#crate-version-expressions).

```toml
[package.metadata.green.deps.openssl-sys]
network = true
[package.metadata.green.deps.'zipsign-api@0.1.5']
network = true
[package.metadata.green.deps.'something_else:>=0.11, <1']
network = true
```

*This environment variable takes precedence over any `Cargo.toml` settings:*
```shell
export CARGOGREEN_DEPS_NETWORK="openssl-sys;zipsign-api@0.1.5;something_else:>=0.11, <1"
```

