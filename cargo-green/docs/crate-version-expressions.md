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

