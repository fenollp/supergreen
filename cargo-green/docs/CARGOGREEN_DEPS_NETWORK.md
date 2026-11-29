By default, neither `rustc` calls nor build script runs have access to the network. This setting grants access to some dependencies.

Settings are per package expression, `;` separating them in the environment variable:
* `name`: all versions of that crate
* `name@version`: that version only, a partial one such as `1.4` being any `1.4.x`
* `name:requirement`: the versions matching that requirement

```toml
[package.metadata.green.deps.openssl-sys]
network = true
[package.metadata.green.deps.'zipsign-api@0.1.5']
network = true
[package.metadata.green.deps.'something_else:>=0.11, <1']
network = true
```

A grant covers both compiling the package and running its build script.

Requirements are `cargo`'s, as written in `[dependencies]` (see [Specifying Dependencies](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html)):
* `name:1.2.3`: `>=1.2.3, <2.0.0`
* `name:0.1.5`: `>=0.1.5, <0.2.0`
* `name:~1.2.3`: `>=1.2.3, <1.3.0`
* `name:>=1.2`, `name:<1.5` or `name:>=1.2, <1.5`: comparisons, all of which must hold
* pre-releases only match requirements naming one, such as `name:>=1.0.0-alpha`

Each set of versions has one spelling, others fail and name it. For example write:
* `name@1.2.3`, not `name@=1.2.3` nor `name:=1.2.3`
* `name@1.2`, not `name:~1.2` nor `name:1.2.*`
* `name@1`, not `name:1`
* `name:1.2`, not `name:^1.2.0`
* `name:>=0.11, <1`, not `name:0, >=0.11`
* `name`, not `name:*` (and unlike it, this is also about pre-releases)

A setting for some version wins over the crate's versionless one.
A setting for an `@`-specific version wins over a `:`-expression.
However, overlapping `:`-expressions are an error.
Between `@`s, the most precise wins: `name@1.4.3` over `name@1.4`.

[`cargo-deny` reads these the same way](https://embarkstudios.github.io/cargo-deny/checks/cfg.html#package-specs), as do [package ID specs](https://doc.rust-lang.org/cargo/reference/pkgid-spec.html) for `name@version`. Not for `name:requirement` though: there `name:1.4` is `name@1.4`, any `1.4.x`, whereas here it is `>=1.4.0, <2.0.0`.

If a setting matches nothing that's an error. Make sure your `Cargo.lock` is up to date as `cargo green` will not refresh it (unless asked to). So run e.g. `cargo generate-lockfile` first.

*This environment variable takes precedence over any `Cargo.toml` settings:*
```shell
export CARGOGREEN_DEPS_NETWORK="openssl-sys;zipsign-api@0.1.5;something_else:>=0.11, <1"
```

