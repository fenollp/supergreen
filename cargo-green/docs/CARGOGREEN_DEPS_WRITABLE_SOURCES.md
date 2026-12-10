By default, sources are mounted read-only, for both `rustc` calls and build script runs. This setting lets some dependencies write into their own sources (eg. a build script running `npm install`), as `cargo` would. What its build script writes there is then seen when compiling it. What gets written never reaches your sources nor your `$CARGO_HOME`.

It takes [crate version expressions](#crate-version-expressions).

```toml
[package.metadata.green.deps.librqbit]
writable-sources = true
```

*This environment variable takes precedence over any `Cargo.toml` settings:*
```shell
export CARGOGREEN_DEPS_WRITABLE_SOURCES="librqbit"
```

