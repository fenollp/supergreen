Settings as `[package.metadata.green]` holds them, for when there is no `Cargo.toml` to write them in. Such as when `cargo green install`-ing something that requires tedious settings.

Its value is either TOML (a document, or an inline table) or the path to a file of it. A value holding no `=` nor line breaks is a path.

These settings replace any of `Cargo.toml`: none of those get read when `$CARGOGREEN_TOML` is set. Nor can they inherit any (`workspace = true`). Setting this along any environment variable that overrides `Cargo.toml` settings (eg. `$CARGOGREEN_SET_ENVS` or some `$CARGOGREEN_PKG_<expr>_NETWORK`) is an error.

```shell
cat >settings.toml <<'TOML'
set-envs = [ "TYPENUM_BUILD_CONSTS" ]
add.apt = [ "libssl-dev=3.0.*" ]
[pkg.openssl-sys]
network = true
[pkg.'something_else:>=0.11, <1']
network = true
TOML
CARGOGREEN_TOML=settings.toml cargo green install some-cli

CARGOGREEN_TOML='{ pkg = { openssl-sys = { network = true } } }' cargo green install some-cli
```

