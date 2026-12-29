A comma-separated list of names of features to activate.

A name that does not match exactly is ignored, with a warning.

With experiments on other than `buildscriptsources`, `cachebuildkit`, `compactcontexts`,
`compactfolder`, `compactimages`, `finalpathcomments`, `finalpathnonprimary` and `rerunsfail`
(and `nixcrates`, `packagelistfallback` and `unpackedresults`), results are neither
reused nor stored: these may change what builds make (or check that they make the same), and results
would get reused without them.

When a Containerfile is too big for the runner (BuildKit's 16 MiB limits), or may be (from 3MiB on),
dependencies' stored results are handed to it instead of their recipes (as `unpackedresults` always
does). The `compact*` experiments hand them over in other ways, once it refused one as too big.
These hand stored results over, so they can't be on along with experiments that keep results from
being stored.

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
  - Results are kept: these mounts are part of the recipes they're named after.

* `cachebuildkit`:
  - Write BuildKit build cache to disk
  - Reuse it from disk

* `compactcontexts`:
  - Hand each result over as an image of its own. Not with other `compact*` experiments.

* `compactfolder`:
  - Unpack results on this host and hand them all over as one local build context. Along with
    `compactimages`: only those that can't be stacked.

* `compactimages`:
  - Group results into reusable images of many layers. Results mounted whole can't be stacked:
    they are handed over one by one, unless `compactfolder` is on too. Images only cost their first
    time, and the local context then has little to send again.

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
  - When disabled: `$CARGO_INCREMENTAL` is set to `0`, as incremental compilation passes
    `-Cincremental=<random path>`, making for different bits, busting cache.
  - See <https://doc.rust-lang.org/cargo/reference/config.html#buildincremental>

* `nixcrates`:
  - With the `nix` runner: build crates the way Nix projects do, to share them across projects.
  - Each crate is a derivation made only of its sources, its dependencies' derivations, the
    official toolchain and Nixpkgs' C toolchain (not of the base image): the same crate, with the
    same features and flags, gets the same store path in any project, so a binary cache
    (`nix copy`, Cachix, ...) serves it to all.
  - These store paths are kept from Nix's garbage collection (under `nix/gcroots/` in the cache
    directory), and results get named apart (`.nix.tar.zst`): what links isn't BuildKit's bits.
  - When disabled: bases are built whole, from their image's layers, when their OS packages
    get pinned: results are then the same bits as BuildKit's.

* `norewrite`:
  - Builds see the host's paths: the target dir, `$CARGO_HOME`, `$RUSTUP_HOME` and the workspace's,
    rather than `/target`, `/usr/local/cargo`, `/usr/local/rustup` and `/cargo-green`.
  - Results are neither reused nor stored: they are named as usual but hold the host's paths.
  - Helps find what makes builds differ: a crate built with and without a runner should then be
    the same, bit for bit (see `./hack/norewrite.sh`).

* `norwsources`:
  - Build scripts can't write into their crate's sources: these get mounted read-only.
  - Helps find the build scripts that write there: they fail.
  - When disabled: build scripts can write there, as on the host, but what they write gets
    thrown away once they're done. (`rustc`s that build scripts call may write temp files there.)
  - See [cargo#9455](https://github.com/rust-lang/cargo/issues/9455) about making them read-only.

* `packagelistfallback`:
  - A build of a local package that fails seeing only its own files (see [local packages](#cargogreen_runner))
    gets built again seeing all of the workspace (but what `.dockerignore` names), with a warning.
    Only what that second build says reaches `cargo`.
  - Rustc gets built again when it said it misses files (`No such file or directory`, `couldn't read`,
    `file not found for module`), build scripts on any failure.
  - The results of a package built that way are named after all of the workspace: edits anywhere
    in it rename them. Better list such files in the package.

* `repro`:
  - Try and test for builds hermeticity and reproducibility.
  - See <https://docs.docker.com/reference/cli/docker/buildx/build/#no-cache-filter>

* `rerunsfail`:
  - Fail instead of only warning when steps that should be in cache are ran again (eg. after BuildKit's GC).

* `unpackedresults`:
  - Always give dependencies' results (see below), not only when a Containerfile may be too big.
  - Reuse stored results without calling the runner, which then only builds crates that have none.
  - Only reuses a result made by the very recipe it would be built with (results are named after
    theirs): with only others (eg. an older `cargo-green`'s), it gets built again.
  - Give the runner the results of dependencies instead of their recipes: unpacked once into
    `$XDG_CACHE_HOME/cargo-green/unpacked`, handed over as one local build context. Without this
    experiment, that's only done for Containerfiles from 3MiB on (BuildKit can't take one over ~4MiB
    in), or once the runner refused one as too big.
  - The runner then never rebuilds what results hold (eg. after BuildKit's GC).
  - Cache keys stay those of the whole Containerfile, which the final path still gets.

*Use by setting this environment variable (no `Cargo.toml` setting):*
```shell
export CARGOGREEN_EXPERIMENT="finalpathnonprimary,repro"
```

