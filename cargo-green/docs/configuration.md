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
[workspace.metadata.green.deps.openssl-sys]
network = true

[package.metadata.green]
components.workspace = true # Gets [ "rust-src" ]
add.apt.workspace = true
[package.metadata.green.deps.openssl-sys]
workspace = true
```
What gets inherited is used as is, but for tables: keys written along `workspace = true` replace theirs, eg. `openssl-sys = { workspace = true, network = false }`. Lists can't be added to (unlike with [dependencies](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html#inheriting-a-dependency-from-a-workspace)' `features`). `[package.metadata.green]` having only `workspace = true` inherits it all. That package is the one `cargo` is pointed at: the workspace's root, or that of `--manifest-path`. As with `cargo`, `[workspace.metadata.green]` applies to nothing by itself: a virtual manifest (without `[package]`) has no settings.

Environment variables that are prefixed with `$CARGOGREEN_` override TOML settings.

```shell
export CARGOGREEN_REGISTRY_MIRRORS=mirror.gcr.io
cargo green build
```

As `cargo` does, unknown keys only get warned about (`unused manifest key`): settings of newer versions don't fail older ones.

