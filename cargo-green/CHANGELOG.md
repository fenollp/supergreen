# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.30.0](https://github.com/fenollp/supergreen/compare/v0.29.0...v0.30.0) - 2026-12-28

### Added

- *(runner)* podman builds through buildctl, with a buildkitd in a podman container of ours (podman-container://supergreen-buildkitd), as Podman's own builds are Buildah's
- *(relative)* picked files go a day after their last use, as edits pile them up
- *(relative)* local packages' builds see only what cargo package --list gives (and their root's files), copied apart as each dir has one .dockerignore
- *(runner)* buildkit manages builders, caches and images with docker's buildx when there's one and no $BUILDKIT_HOST, building on the managed builder through its container
- *(runner)* buildkit, building through buildctl with the buildkitd at $BUILDKIT_HOST, so with no Docker CLI nor builders to set up, and the same recipes as docker's
- *(pkg)* writable crates also get their own $OUT_DIR writable as they compile, as tauri's generate_context! writes there
- name results of local code after its files' contents, so these get stored and reused too, by any runner
- *(bwrap)* key stages reading build contexts by their files' contents, so local crates' get kept too
- *(nix)* build pinned bases whole from their image's layers, so results are BuildKit's bits under its names, and experiment nixcrates to share crates across Nix projects
- *(nix)* pin OS packages with bubblewrap, as Nix builds have no network: bwrap from $PATH, else Nixpkgs'
- *(add)* pin Debian packages to the base image's snapshot, then install them offline from ADD --checksum'd .debs
- *(bwrap)* pull Docker Hub images through $CARGOGREEN_REGISTRY_MIRRORS first, as BuildKit does
- *(bwrap)* name all the architectures images do, and match arm's variant
- bwrap runner: builds stages with bubblewrap on the host, results are BuildKit's bits
- *(nix)* name nix results apart (out-<hash>.nix.tar.zst), as what Nix links isn't BuildKit's bits
- *(doctor)* check what the nix runner needs of Nix: nix-store, a sandbox, bwrap within it
- nix runner: builds stages with nix-build, results of crates that don't link are BuildKit's bits
- give dependencies' results instead of their recipes when a Containerfile may be or is too big for BuildKit, not only with unpackedresults
- *(unpackedresults)* give a dependency's result as only the paths mounted from it, and none nothing mounts
- *(unpackedresults)* reuse stored results without the runner, which then only builds what has none
- unpackedresults experiment: give the runner dependencies' results, unpacked in one local build context, instead of their recipes
- experiment norewrite: builds see the host's paths and skip results, so ./hack/norewrite.sh can check they're the same bits with and without a runner
- *(hack)* rustcorder.sh tells whether a rustc builds other bits when arguments cargo-green sorts come in another order
- *(results)* name results after their recipe too, keeping them all: going back to one finds its result
- *(results)* put the recipe's digest in results' head, so one of another recipe is told from its head alone
- *(stats)* name the crates rebuilt and why, down to the dependency whose recipe changed, and count those compiled on the host
- *(stats)* say why stored results were not reused, in the words of the recipe (eg. env FOO, a dependency's recipe)
- *(md)* digest the whole recipe, dependencies' included, so a result built on their older outputs is not reused
- *(results)* only reuse a result made by the very recipe it would be built with, else run it on the host
- experiment compactfolder: when compacting, hand results over unpacked, in one local build context (with compactimages: those not grouped)
- experiment compactimages: when compacting, group results into reusable images of many layers
- experiment compactcontexts: failing on BuildKit's 16MiB gRPC limit, pass dep results as OCI layout build contexts from a cas dir doctor checks, and say so at the end of the final path
- keep --cfgs and --check-cfgs in cargo's order only for a rustc that writes them in order into .rmeta files (as 1.73 to 1.98 do), as a challenge tells
- challenge the base's rustc ahead of builds, as the plugin prebuilds, storing its answers by base and version until unused, and doctor asks again
- experiment norwsources: mount read-only the sources build scripts run in, to find those that write there
- [**breaking**] store build scripts' OUT_DIR files along with their package's dir, so no two results share file names
- neither reuse nor store results when experiments that may change what builds make are on
- [**breaking**] name the workspace's root /cargo-green in builds rather than /work, a path hosts may have too

### Fixed

- *(install)* its target dir in $TMPDIR goes once installed, as cargo install's own does, as each install left one
- *(tmp)* out dirs of apt pins and challenges go whatever the build does, and sentinels a day after their last use, as they piled up
- *(build)* pass Containerfiles to buildx as files, in dirs of ours, as from STDIN it makes dirs of $TMPDIR that stay when it dies of a SIGHUP or SIGPIPE
- *(clean)* with runners nix and bwrap leave builders alone too, as listing them ran nix or bwrap with buildx ls and failed
- *(bwrap,nix)* chowns succeed doing nothing in namespaces of one uid, and in Nix's sandbox setid chmods too, as packages' scripts do these (e.g. dbus's)
- *(experiments)* keep results with buildscriptsources, as its mounts are part of the recipes they're named after
- *(given)* keep stages of given dependencies after those they build on, else BuildKit takes these for images (e.g. writable RapidRAW)
- wrappers get the plugin's settings over chitchat, now always on, as exec fails with env strings past 128KiB (e.g. hundreds of pinned packages)
- *(apt)* refuse name=version packages, as apt-get satisfy only takes dependencies' syntax: name(=version)
- *(apt)* fail when packages asking for exact versions can't get pinned, rather than install others online
- *(builder)* retry pulling its image when registries answer 5xx or 429
- *(bwrap)* pin Debian packages then install them offline too, from src=/debs, as BuildKit names what it ADDs into a dir
- *(bwrap)* expand COPY paths and RUN mount sources with the stage's ENVs too, as writable sources need
- *(bwrap)* pull each image once, wrappers then read it off disk without asking its registry
- *(given)* read mounts' paths from src= only, as written since a9326f4e
- *(compact)* remount from src=, as mounts are written since a9326f4e, not source=
- *(unpackedresults)* never give results of local code, nor of crates built on some, as these may be of its code before edits
- *(rustc)* mount the sources of the crates it depends on that export macros, for a base rustc that reads them (since 1.70, for format_args! in their macros) and makes different bits without them, as a challenge tells
- *(challenges)* without a runner, still read the answers stored for the base, for recipes to be written as with one and its results reused
- *(tests)* projects_share_stages skips homes that are also paths in containers, as /usr whose xx tools passed for host paths
- *(builder)* test races to create builders through the shell's noclobber, as uutils' mkdir lets two racing ones succeed
- *(build)* pass on what builds print as they printed it, not trimmed nor without blank lines: cargo keeps build scripts' output, and only reads directives that start lines
- *(rustup)* read a pinned toolchain's manifest and components where rustup installed it, eg. stable-aarch64-unknown-linux-gnu rather than 1.93.1-aarch64-unknown-linux-gnu

### Other

- *(green)* what cargo green computes for its wrappers lives in one Computed struct, none of which TOML can set (base.debs could), by what serde names
- *(runner)* a Backend per runner says what builds its stages (buildx, buildctl, nix-build, bwrap), runner predicates and builds dispatching on it
- *(runner)* a module of small files: runners, their executables, their env vars
- *(build)* a module of small files: calls, effects, failures, reusing results, sent Containerfiles, STDIOs, untarring
- *(build)* calls' arguments say what recipes show of them as they get added, rather than recipes filtering the whole call's text by prefixes
- *(runner)* has_cli() for what needs a docker or podman CLI (builders, du, image locking, push), as a BuildKit runner may come without
- exact versions of OS packages read name(=1.2), and hack/docs.sh sees settings rustfmt splits over lines or named with digits
- move the registry client out of bwrap/, for the nix runner to list images' layers too
- *(add)* name the check for apk images is_alpine
- *(add)* move add.rs to add/mod.rs
- *(runner)* list what each runner does, one item per runner
- *(README)* how to install the bwrap runner, and that it installs nothing on the host
- share the Containerfile dialect parser and the tar exporter writer between runners
- *(README)* how to install each runner, per platform, and which share results
- *(challenges)* why reading macros' sources is a rustc bug, its two causes and their fixes, with full links
- *(norewrite)* the workspace is at /cargo-green in builds, not /work
- *(tests)* drop replays of recipes, run by hand only and seldom

## [0.29.0](https://github.com/fenollp/supergreen/compare/v0.28.0...v0.29.0) - 2026-12-19

### Added

- *(md)* stamp 3, as md.toml's [set_envs] changes meaning next: older target dirs get cleared; snapshots no longer spell stamps out
- *(base)* install the host toolchain's rust-src and rustc-dev, as they change what rustc builds
- *(pkg)* compile a crate with writable sources with what its build script wrote there, copying them into its run
- *(pkg)* add a writable setting, mounting some crates' sources rw, for build scripts that write into theirs
- *(config)* read settings from $CARGOGREEN_TOML, TOML or a path to some, in place of Cargo.toml ones: for when cargo green install-ing
- *(pkg)* settings per package as [package.metadata.green.pkg.<expr>], which $CARGOGREEN_PKG_<NAME>[_<VERSION>]_<SETTING> variables override
- *(config)* inherit settings of [workspace.metadata.green] that say workspace = true, as cargo members do
- *(supergreen)* env, doc and show-rust-base take --manifest-path, as cargo's own subcommands do
- *(config)* only warn of unknown settings, as cargo does of unused manifest keys: settings of newer versions do not fail older ones
- *(upkeep)* while long builds run, remove a few bad or long unused results, from a random sample leaning to the oldest
- *(doctor)* check that ADD --unpack reads all of a result we wrote, both of its zstd frames
- *(results)* put md.toml's own digest and size in the head, for what's read of it alone to be checked, and a signed head to vouch for it
- *(results)* compress md.toml in a zstd frame of its own, its offset in the head, for it to read without decompressing the rest
- only warn when previous stages' steps ran again: experiment rerunsfail, to fail, replaces rerunswarn
- *(clean)* have --dry-run check all results, warning about unusable ones
- *(clean)* `cargo green clean` also removes results, stats, sockets, logs and builders; --dry-run lists these
- *(runner)* CARGOGREEN_RUNNER=none ignores env telling where to build, rather than erroring
- *(ci)* [**breaking**] lower the minimum rust version to 1.33, building fd-find with it
- *(base)* fetch toolchains' archives from $RUSTUP_DIST_SERVER through a build arg, so mirrors keep Containerfiles and cache hits the same
- *(base)* fail when the toolchain's archives can't be pinned, rather than have rustup-init install it online
- *(doctor)* check that archives ADD --unpack'ed then COPY'd keep their files' mtimes, as bases rely on
- *(base)* install toolchains without rustup nor network: ADD --unpack their archives by checksum, then COPY them into place
- *(doctor)* check that proxy settings aren't cache keys: BuildKit leaves these build args out of them
- *(builder)* hand the user's proxy settings to the managed builder's daemon, re-creating it (keeping its cache) when they change
- *(runner)* forward proxy settings in lowercase too, and keep them all out of recipes' build command
- *(doctor)* check that an ADD --checksum's cache key ignores its URL, so fetching from a mirror keeps cache hits
- *(stats)* count crates compiled on the host, with no runner, in the report
- *(install)* let $CARGOGREEN_DEPS_NETWORK grant network with cargo green install, warning it can't be checked
- warn when $CARGO_INCREMENTAL=0 overrides an explicit ask for incremental compilation, when building code one may be editing
- *(base)* install OS packages before rustup-init, so toolchains share that layer
- *(fetch)* prebuild git dependencies too
- prebuild the base of each --target, from cargo green fetch and before building
- *(wrap)* build for the target on a base with its std, and for the host on one without
- add experiment rerunswarn, to only warn when previous stages' steps ran again
- start results with their tarball's digest and size, checked when extracting, as is disk space
- fail saying so when the Containerfile is too big for BuildKit, and drop CI's log checks for that
- size managed builders' cache after the lockfile, and warn when about to be cleaned
- *(doctor)* check $PATH, which now only builds fail on
- show errors the way cargo shows its own, with Green.error
- *(fetch)* check dependency settings once fetched
- *(cache)* export registry caches as OCI image manifests
- write dependency settings as name@version or name:requirement, in TOML keys too
- [**breaking**] drop supergreen sync, rename sync data to sync-data
- fail when $PATH leads to another cargo-green
- fail early when dependency settings match no package of Cargo.lock
- support granting network access to select dependencies
- run rustc and build scripts without network
- make it a BUG when too much follows a result tarball's entries
- compress results as they arrive, without spooling them to disk
- cargo green update: twice if it moved flaky dependencies
- `cargo-green --version` exits 0

### Fixed

- *(wrap)* pass build scripts every variable cargo sets, eg. tauri's $DEP_* whose names hold colons: no shell in between on the host, env rather than export in RUNs
- *(builder)* use the builder another process created meanwhile when it is as wanted, rather than trying to create it again until failing
- *(wrap)* run rustc where cargo does, crates.io crates' and incremental builds' too: what rustc writes and what proc macros read depend on it
- *(md)* keep apart what a crate sets (set_envs) and what its build script printed (rustc_envs), for crates' md.toml to keep the variables they get
- *(build_script)* mount the sources build scripts run in writable, as they are on the host: rustc makes temp dirs there, e.g. for rustix's probes
- *(wrap)* run as is what rustc reads from stdin, as build scripts' probes (e.g. autocfg's) do through $RUSTC_WRAPPER with no runner
- *(remote)* build TLS configs with the aws-lc-rs provider, as rustls 0.23.49 deprecates ClientConfig::builder
- *(final)* be careful not to mention version in test fixtures
- *(final)* the final stage holds every binary built, not whichever got built last, the same way each run
- *(results)* remove bad stored results when met, and replace those of other versions, for builds to store good ones
- have the plugin print wrappers' warnings, once the build is over: cargo would show these again on each later build
- *(results)* never store results of local code, nor of crates built on some, as their names stay the same across edits: they'd be replayed stale
- *(checkouts)* read the repository from FETCH_HEADs of old cargos (eg. 1.33), who fetch all branches and tags
- sandbox all that old cargos (eg. 1.33) build: they put --edition before --crate-name and set no $CARGO_CRATE_NAME, so some ran on the host
- keep proxy settings out of Containerfiles (and their passwords, and cache misses), handing them as build args to RUNs with network access
- *(runner)* keep passwords (eg. of proxies) out of the log of settings passed through
- *(builder)* fetch all that re-creating the builder needs before removing it, so failing to (eg. offline) leaves it be
- *(final)* name installed binaries after their target, as cargo does (eg. jxl_cli), not their crate name dashed
- *(buildrs)* never let cargo watch files only the image has (e.g. /usr/share/wayland-protocols/...), as it would rerun that build script every time
- mount with src= everywhere, not source=: shorter Containerfiles
- *(rustc)* mount externs relative to WORKDIR (with src=) for shorter Containerfiles
- *(checkouts)* find git dependencies' repository from their checkout's root, as a crate may be in a submodule
- *(deps)* switch rustls crypto provider from ring to aws-lc-rs
- *(build_script)* tell build scripts by their build_script_ prefix, as cargo names them after their file
- *(buildrs)* bubble up actual build script error
- set CARGO_INCREMENTAL=0 unless the incremental experiment is on
- *(wrap)* never pass $CARGO_INCREMENTAL, as cargo already turns it into rustc's -C incremental
- *(checkouts)* name checkout stages after their repository, for its members to share one
- *(prebuild)* fetch crates ahead of time when there are 127 or fewer of them
- *(checkouts)* add git dependencies at the commit checked out, not at what FETCH_HEAD last said
- only read settings off --manifest-path or the workspace root, not off a dir named like --package
- map the workspace root to /work, not the dir cargo was run from
- tag the target dirs we create, as cargo would
- never send the target dir as part of a crate's sources
- only say a build was retried when it was, and how many times
- retry the transient runner failures in a missed case
- read the runner's error only once its build's tasks are done
- *(lockfile)* fall back on the workspace's lockfile, not a member's
- *(results)* reuse results of silent runs
- *(cratesio)* unpack crates as 0:0, as cargo does, so rootless runners can

### Other

- find what cargo was pointed at in workspace.rs, and read settings before cargo_green::main, not in it
- move notes commented out of Cargo.toml files into TODO.md
- *(coloring)* rename Green::error to fail: it's for what we're stopping on
- *(results)* tell results from other files apart from extracting them
- *(base)* a toolchain installed from its archives has the same files as when rustup-init installs it, when docker is around
- *(envs)* name proxy settings by their macros, and sort these all case-insensitively
- *(envs)* name env vars by their macros
- *(README)* install with --locked, suggesting it for the best cache hits
- *(doctor)* move ContextDir to build_context.rs
- *(base)* pick how the toolchain gets installed apart from the base's block
- *(stats)* one file per struct, under stats/
- *(README)* add a Security section
- *(README)* add a Working offline section
- *(base_image)* Green.base also holds the toolchain and the Rust base made of it
- *(fake)* FakeFs::file takes bytes, so tests write results through it
- drop what's left of base-image-inline
- *(stage)* name stages through Stage methods only, try_new being private and Stage::new for tests
- *(base_image)* Green::rust_base_spec, with a baseline() of packages for every base
- *(tree)* plain fields for the build script name and checkouts, mutated through &mut Tree
- *(md)* Rust bases as Md stages, appended the way other stages get appended
- *(progress)* one match arm per base stage name
- use the names of actual Rust bases
- pass the Rust base stage as Green.rust_base, named rust-<hash> of its text
- *(deps)* unmatched settings are told whether set in TOML or env
- *(main)* back to one match arm per subcommand, update checking dependency settings too
- *(main)* resolve the workspace and read its manifest and lockfile in one place
- *(README)* give crate version expressions their own section
- *(lockfile)* a CargoLock type, and finding the workspace in its own module
- rename Paths.cwd to Paths.wroot, what it has become
- gather dependency settings under deps/, ready for more of them
- *(lockfile)* gather tests in their module
- *(main)* check $PATH and install settings before handling update
- find RUN instructions whatever their flags
- hash with sha2 alone, dropping sha256
- *(lockfile)* drop needless async
- *(set-envs)* listed variables reach every crate, even when set but empty
- how set_envs empty values round trip, and what invalidates results on generated crate graphs
- use wildcard imports for proptest's prelude
- *(deps)* Bump proptest from 1.11.0 to 1.12.0
- pin the rustup toolchain to a release: stable to x.y.z, beta and nightly to a date

## [0.28.0](https://github.com/fenollp/supergreen/compare/v0.27.0...v0.28.0) - 2026-11-19

### Added

- *(doctor)* crates.io sources must have their crates
- drop the crates.io index symlink
- *(cache)* bucket on-disk cache entries by the first byte of their hash
- *(build)* read the runner's progress, failing on rebuilt deps and big contexts
- *(stats)* recap what a build cost and saved, once it is over
- *(stats)* wrappers tell the plugin what their crate cost
- *(doctor)* check mount stubs and WORKDIR parents only with bitrepro
- *(base_image)* with bitrepro, make the base image's layers' contents the same from build to build
- *(base_image)* with bitrepro, timestamp what the base image's RUNs change
- *(experiments)* bitrepro, touching what our RUNs write and the dirs holding it
- *(experiments)* ignore unknown names, with a warning
- *(coloring)* warn the way cargo does
- *(results)* stream results rather than holding them in memory
- *(supergreen)* color doc and doctor the way cargo does
- *(supergreen)* doctor reports on the host and what we assume of BuildKit
- *(sys)* fs() makes hard links, tells owners, sockets and sizes on disk
- *(supergreen)* builder create, using BUILDX_BUILDER=<name>
- *(results)* unusable results just recompile
- *(remote)* pool buildx's current builder
- *(remote)* pool builders we do not manage
- *(green)* carry $BUILDX_CONFIG to docker calls
- *(chitchat)* wrappers stop once the plugin is gone
- *(chitchat)* wrappers have the plugin forget Mds they (re)write
- *(chitchat)* the plugin serves Mds to its wrappers over a local socket
- *(envs)* pass $RUSTFLAGS & co only as rustc's arguments
- *(rustc_arguments)* expand @argfiles
- *(runner)* CARGOGREEN_RUNNER=none errors when told where to build
- *(build_script)* also mount crates' sources $DEP_<links>_<key> values point into
- *(remote_pool)* pool connections to tcp:// daemons, terminating TLS
- *(remote_pool)* pool connections to ssh:// daemons
- *(remote)* get daemon from the active docker context
- *(remote)* reach tcp:// daemons over TLS
- *(remote)* a managed builder per remote daemon
- *(logging)* log from the start of cargo green
- single COPY (via --parents) per out stage
- rename stdio/errcode files
- set tar chmod + ensure stdio_and_errcode_files_never_reach_host_disk
- RUN scripts as heredocs, not backslashed lines
- *(sys)* lift what cargo reads from us into a Cargo device
- *(redact)* only log values of environment variables known to be harmless
- *(results)* compress with zstd, through pure-Rust ruzstd
- *(final)* check $CARGOGREEN_FINAL_PATH is writable on startup
- *(sys)* add unit tests with mocked side effecting devices (IO, ...) and snapbox
- *(sys)* OCI images resolution operations
- *(sys)* git repo operations
- *(sys)* Runner builds operations
- *(sys)* lift filesystem side effects
- *(sys)* introduce injectable side effects for better testability
- *(envs)* sh: quote fewer things
- *(dirs)* introduce virtual_cwd
- *(relative)* skip serializing empty values to Md
- *(md)* add helper to render containerfile
- *(image_uri)* do not attempt locking images when Runner::None
- feat build: somewhat more informative logging on disk quota errors
- only say what extra command we fork when given cargo verbosity flags
- *(wrap)* local crate stage no longer embeds host locations
- *(paths)* call paths.rewrite instead of paths.virtual_target_dir when mounting in rustc wrap + uniformize paths helpers names
- upgrade tests around shell-quote behavior
- *(wrap)* replace ./../ with ../ and save those bytes in large Containerfiles
- *(main)* suggest something when mistyping "cargo green supergreen"

### Fixed

- *(ci)* set workspace.lints.cargo unused_workspace_dependencies
- *(build)* build scripts' warning and error cargo messages
- *(builder)* builders resolve through the host's upstream DNS
- *(rustc_arguments)* sort only what's order-free
- *(rustc_arguments)* read arguments as rustc does
- *(wrapper)* say how to run cargo-green when set as $RUSTC_WRAPPER by hand
- *(build_script)* run a reused build script locally without a runner
- *(relative)* read back Md stages with nothing to keep or lose
- *(supergreen)* error instead of panicking on builder/push without a runner
- *(envs)* no longer forward non-rustc CARGO_TARGET_..._{LINKER,RUNNER}
- *(builder)* tell which daemon a user's builder is not pooled for
- *(builder)* tell local registries apart by parsing their host
- *(builder)* do not fail on cleaning up the buildkitd config
- *(checkouts)* decode the %-encoded file:// URL of git DBs
- *(md)* check stamp before strict parsing, bump it
- *(build_script)* mount the $OUT_DIRs that links metadata points into
- *(md_id)* parse MdIds of build script exes and out dirs without panicking
- *(envs)* rewrite EOR lines of multiline values as 'E'OR to protect RUNs' HEREDOCs
- *(md)* read set_envs back in the order build scripts printed them
- *(build)* keep a build's output lines as they were written
- *(rustc_arguments)* sort externs so order doesn't miss results
- *(md)* don't mount a dependency's build script's deps into its own dependents
- *(md)* mount only a library's .rlib/.rmeta into dependents, not its other crate types
- *(build_script)* mount a build script's sources where it runs from
- *(paths)* rewrite all paths of a list (e.g. $PATH), not just the first
- *(rustc)* use the container's incremental dir, as rustc's call does
- *(paths)* rewrite every $CARGO_HOME path of a text, not just the first
- *(relative)* .dockerignore target dirs that are nested under a crate's mounted dirs
- *(tests)* address clippy::significant_drop_tightening
- *(paths)* rewrite the bare target dir, as the bare project dir
- *(logging)* create log files owner-only
- *(green)* do not pass the environment snapshot to wrappers
- *(stage)* shorten stage names longer than BuildKit allows, rather than erroring
- *(relative)* extend a users .dockerignore while building, then restore it
- *(build)* read build scripts' cargo:: instructions (Rust 1.77+ syntax)
- for `cargo green test` and CARGO_RUSTC_CURRENT_DIR cf. https://github.com/assert-rs/snapbox/blob/f85fb904/crates/snapbox/src/macros.rs#L101
- *(add)* shell-quote OS packages with shell_quote::Sh
- *(dirs)* do not panic showing prebuild errors
- *(build_script)* with buildscriptsources, mount each sources dir once
- *(stage)* fold dashes to the last one
- *(logging)* use try_init instead of panic-ing on errors
- fix wrap: drop dead code WRT filtering out {stage}-{STDOUT,STDERR,ERRCODE}
- *(wrap)* properly drop .dwp files when writing build outputs
- fix stage: please clippy
- *(main)* serialize and pass settings only in wrap cases
- *(main)* revert bad change on "fetch" command
- *(builder)* do not error when removing non-existing builder

### Other

- *(wrap)* generated crate graphs, and replays of recipes
- *(rustc)* with `incremental`, the incremental dir is the container's
- *(build_script)* what a build script's run mounts
- *(md)* dependents mount only the crates they link
- *(wrap)* a crate-graph harness, with scenarios from the recipes corpus
- property tests, on proptest
- *(build)* docker buildx args, failure hints and local rustc settings
- narrow visibilities of items used in their own file only
- async-tar replaces the deprecated astral-tokio-tar
- *(build)* drop the logged digest of the spooled tarball
- *(doctor)* name env vars through all_our_envs' macros
- *(cargo_green)* validate experiments in main(), before init()
- *(base_image)* move orphan tests into a private module
- *(md)* sort what's order-free
- *(build)* un-rewrite runner output in one place
- *(remote_pool)* maybe_start returns its shutdown()
- *(sys)* go through fs() for setup's symlinks
- *(result)* append md.toml to the tar exporter's tarball, rather than wrapping both
- *(build)* keep tests in a private module
- *(result)* keep tests in a private module
- *(remote)* borrow docker context names
- name our file modes
- *(md)* read an Md's stamp on its own
- *(wrap)* name the crate envs cargo sets
- *(build)* set SOURCE_DATE_EPOCH to 8, rather than 42
- *(build)* declare SOURCE_DATE_EPOCH globally, for the tar exporter to rewrite results' timestamps
- *(build)* name stdio files _, 1 and 2, and tidy unTARing
- *(result)* read and write results through fs(), in one pass
- *(CARGOGREEN_RUNNER)* none only reads the results cache
- *(cratesio)* named_stage reads the crate name off its <name>-<version> dir
- *(green)* let with_env take owned values too, use Vars::from
- *(BUILDX_BUILDER)* show building with your own remote builder
- *(remote)* read a docker context by name
- *(builder)* pass buildkitd's insecure entitlement as --flag=value
- *(build_script)* assert the order of $DEP_* out dirs found (IndexSet equality ignores order)
- *(build_script)* share splitting $DEP_* values into words
- *(cargo_green)* read the runner and dirs before the settings
- *(builder)* decide builder setup apart from running it
- *(builder)* a typed Driver, named as buildx names drivers
- *(stage)* AsStage::mounts() returns impl IntoIterator
- *(md)* add Md::{mount_out_dir_of,mount_output}
- *(stage)* Stage::{local,incremental,output} can't fail
- *(green)* check computed and env-only settings in Green::try_new
- build Vars and Green envs from string pairs
- *(md)* replace Md.buildrs with Md::is_buildrs_run (ie. writes_to.is_some())
- *(md)* rename some Md struct fields
- log wrappers' errors once, from main
- move some fixtures into files
- *(cratesio)* drop an unwrap for an unlikely case
- *(builder)* match BUILDX_BUILDER docs to code, explain the managed builder
- introduce a dotd module
- *(md)* skip mount paths that have no file name instead of unwrapping
- document ImageUri methods and Effects
- *(dirs)* make rewrite_cwd #[cfg(test)]
- *(dirs)* swap is_named_same_as_virtual_target_dir for virtual_target_dir()
- *(build)* return a Built struct instead of a 5-tuple
- *(final)* split and simplify
- *(final)* read envs once only
- *(supergreen)* read envs once only
- *(wrap)* no need to own that pwd
- *(logging)* setup and drop some more direct env reads
- *(main)* read args from cmd instead of re-skipping again
- *(cargo_arguments)* ask for OsStr instead of String args
- refacto hashing: more testable code again
- restrict pwd() invocations to only from within main.rs
- tidy up args passed to wrappers
- refacto vars: extract env-reading for testability
- *(deps)* Bump astral-tokio-tar from 0.6.4 to 0.7.0
- refacto chmod: mention it only where needed
- further type mount_flag
- turn replace_carefully into replace_tokens
- *(target_dir)* move under dirs mod
- ./hack/latest_buildkit.sh | tee cargo-green/latest_buildkit.txt
- split dirs module into files
- move dirs module to a directory
- *(main)* replace custom EEXIT str matching with typing
- *(target_dir)* rename TARGET_DIR to HOST_TARGET_DIR
- release v0.27.0

## [0.27.0](https://github.com/fenollp/supergreen/compare/v0.26.0...v0.27.0) - 2026-07-24

### Added

- use strip-ansi-escapes crate instead of custom simplistic code
- *(dirs)* add context to create_current_target_dir errors
- *(main)* skip some unsafe envs-setting we set via cmd
- discard errored results
- log some file reading operations with more context
- *(md)* write Md TOMLs atomically
- *(wrap)* no more stdios/errcode files in out_dir mounts
- *(md)* let's stamp Md.s for compatibility
- *(main)* warn on usage when calling plugin without cargo, again
- forbid unhandled CARGOGREEN_* env vars
- *(image_uri)* allow overriding syntax image
- *(main)* warn on usage when calling plugin without cargo
- read given --target <TARGET> & handle cross-compilation paths
- *(wrap)* do not pass down more cargo-only envs
- *(build)* support another buildkit_interrupted transient reason
- *(wrap)* do not pass down cargo-only CARGO_BUILD_WARNINGS env

### Fixed

- *(main)* properly guess cargo command by actually parsing its optional arguments
- actually use unsafe env::set_var in a safe way, in single-threaded code
- do not ignore errors where it matters when streaming bytes
- *(build)* correctly handle legacy way of passing metadata to cargo
- make errors while writing results non-fatal
- fwd to cargo /after/ writing toml to avoid racey Md reads of files written
- appease clippy on some minor thing
- *(build)* avoid silently skipping build failures
- *(build_script)* PWD is actually CARGO_MANIFEST_DIR as git workspace members show

### Other

- *(build)* avoid repeating substring pattern
- *(runner)* use a wider net when catching 'em runner envs pokemons
- move more strings to all_our_envs
- *(main)* thats a match
- macro-define envs from/for rustup/cargo/rustc
- introduce envdocs and envdocs2
- move CARGOGREEN_ defining macros to all_our_envs
- *(buildscriptsources)* keep buildrs deps srcs in some scenarios
- *(dirs)* easier-to-read target_dir computation
- ./hack/latest_buildkit.sh
- *(build)* make Effects::try_to_help somewhat easier on the eyes
