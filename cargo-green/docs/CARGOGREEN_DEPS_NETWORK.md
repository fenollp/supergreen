By default, neither `rustc` calls nor build script runs have access to the network. This setting grants access to some dependencies.

Settings are per package name, optionally per version requirement:

```toml
[package.metadata.green.deps.openssl-sys]
network = true
[package.metadata.green.deps.zipsign-api.'0.1.5']
network = true
[package.metadata.green.deps.something_else.'0, >=0.11']
network = true
```

A grant covers both compiling the package and running its build script. A version requirement's setting wins over the package's.

The environment variable setting uses semicolons (`;`) to separate package expressions:
* `name`: all versions of that crate
* `name@requirement`: the versions matching that requirement

Requirements are `cargo`'s, as written in `[dependencies]` (see [Specifying Dependencies](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html)):
* `0.1.5` or `^0.1.5`: `>=0.1.5, <0.2.0`
* `~1.2.3`: `>=1.2.3, <1.3.0`
* `1.2.*`: `>=1.2.0, <1.3.0`
* `=1.2.3`: that version only
* `>=1.2, <1.5`: all of these comparisons
* pre-releases only match requirements naming one, such as `1.0.0-alpha`

This is not how [package ID specs](https://doc.rust-lang.org/cargo/reference/pkgid-spec.html) read, though they look alike: there `name@1.4` is any `1.4.x` and `name@1.4.3` that version only. Here they are `>=1.4.0, <2.0.0` and `>=1.4.3, <2.0.0`.

If a setting matches nothing that's an error. Make sure your `Cargo.lock` is up to date as `cargo green` will not refresh it (unless asked to). So run e.g. `cargo generate-lockfile` first.

*This environment variable takes precedence over any `Cargo.toml` settings:*
```shell
export CARGOGREEN_DEPS_NETWORK="openssl-sys;zipsign-api@0.1.5;something_else@0, >=0.11"
```

