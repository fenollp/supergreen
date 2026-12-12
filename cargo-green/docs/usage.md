```shell
# Usage:
  cargo green supergreen setup                                   Create required symlinks
  cargo green supergreen env [ENV ...]                           Show used values
  cargo green supergreen doc [ENV ...]                           Documentation of said values
  cargo green supergreen show-rust-base                          Show base stage in use
  cargo green update
  cargo green fetch                                              Pulls images and crates
  cargo green supergreen push                                    Push cache image (all tags)
  cargo green supergreen builder [ { recreate | rm } --clean ]   Manage local/remote builder
  [BUILDX_BUILDER=NAME] cargo green supergreen builder create    Create a builder
  cargo green supergreen doctor                                  Diagnose setup, runners, dirs and builder
  cargo green clean [--dry-run]                                  Remove what all projects share: results, builders, logs
  cargo green supergreen -h | --help
  cargo green supergreen -V | --version
  cargo green ...any cargo subcommand...

# Try:
  cargo clean # Start from a clean slate
  cargo green build
  cargo green supergreen env CARGOGREEN_BASE_IMAGE 2>/dev/null
  cargo green supergreen help
  { cargo green supergreen setup 2>/dev/null || true; } | sudo /bin/sh -xe
  cargo green supergreen doctor

# Suggestion:
  alias cargo='cargo green'
  # NOTE: `cargo clean` is then `cargo green clean`! For just your project's target directory: `command cargo clean`
  # Now try, within your project:
  cargo fetch
  cargo test
```


