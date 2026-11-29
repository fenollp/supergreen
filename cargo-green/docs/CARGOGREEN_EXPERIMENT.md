A comma-separated list of names of features to activate.

A name that does not match exactly is ignored, with a warning.

* `bitrepro`:
  - Make BuildKit's build cache bit-reproducible (as far as Containerfiles go):
    RUNs `touch` what they wrote to `$SOURCE_DATE_EPOCH`, and `rm` logs & caches.
  - When disabled: rely on cache keys being made of contents (not mtimes) & on
    the TAR exporter rewriting results' timestamps.
  - Results are bit-reproducible either way.

* `buildscriptsources`:
  - Mounts build scripts' dependencies' sources so build scripts that
    read a dependency's bundled files at execution time may find them
    (eg. <https://lib.rs/crates/protoc-bin-vendored> ships `protoc` binaries).

* `cachebuildkit`:
  - Write BuildKit build cache to disk
  - Reuse it from disk

When a Containerfile is too big for the runner, dependencies' results are handed to it
instead. By default: grouped in reusable images of many layers, except for what can't be stacked
(build scripts' `OUT_DIR`s), which gets unpacked into one local build context. To compare:

* `compactcontexts`:
  - Hand each result as an image of its own.

* `compactfolder`:
  - Unpack every result into the local build context.

* `compactimages`:
  - Group what can be into images, hand each other result as an image of its own.

* `finalpathcomments`:
  - Write final containerfile on every rustc call.
  - Contains internal debugging structs: as commented TOML
  - Helps e.g. debug builds failing too early.

* `finalpathnonprimary`:
  - Write final containerfile on every rustc call.
  - Perfect format to share the file.
  - Helps e.g. debug builds failing too early.

* `incremental`:
  - Also wrap incremental compilation.
  - See <https://doc.rust-lang.org/cargo/reference/config.html#buildincremental>

* `repro`:
  - Try and test for builds hermeticity and reproducibility.
  - See <https://docs.docker.com/reference/cli/docker/buildx/build/#no-cache-filter>

* `rerunswarn`:
  - Only warn instead of failing when steps that should be in cache are ran again (eg. after BuildKit's GC).

*Use by setting this environment variable (no `Cargo.toml` setting):*
```shell
export CARGOGREEN_EXPERIMENT="finalpathnonprimary,repro"
```

