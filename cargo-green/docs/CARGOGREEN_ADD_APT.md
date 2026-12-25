Adds OS packages to the base image with `apt install`.

These, and the packages every base installs (`ca-certificates gcc libc6-dev`), get pinned: on Debian images (which say which [snapshot](https://snapshot.debian.org) of the Debian archive they were made from), a build resolves them once against that snapshot and lists each `.deb`'s URL and SHA256. Bases then `ADD --checksum` these and install them without network: the same files anywhere, any time. There is nothing to commit: the (locked) base image decides which packages these are. `~/.cache/cargo-green/debs/` keeps these lists only to save time. Security updates published since the base image come with a newer base image. On other images, or when resolving fails, apt installs whatever is current (with a warning). Except when some packages ask for an exact version (e.g. `libssl-dev(=3.5.5-1~deb13u2)`) and resolving fails (e.g. that version isn't in the image's snapshot): then builds fail, rather than install something else.

Supported syntax:
* `libssl-dev`
* `libssl-dev(>=3.5)`
* `libssl-dev(=3.5.5-1~deb13u2)` *is the encouraged usage for better build cache hits*
* `libssl-dev=3.5.5-1~deb13u2`, as `apt-get install` takes it, is refused: `apt-get satisfy` only takes dependencies' syntax

See also:
* `add.apk`
* `base-image`

```toml
[package.metadata.green]
add.apt = [ "libpq-dev", "pkg-config" ]
```

*This environment variable takes precedence over any `Cargo.toml` settings:*
```shell
# Note: values here are comma-separated.
export CARGOGREEN_ADD_APT="libpq-dev,pkg-config"

# Inspect the resulting base stage with:
cargo green supergreen show-rust-base 2>/dev/null
```

