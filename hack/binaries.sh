#!/usr/bin/env -S bash -eu
# shellcheck disable=SC2100 # nvs[i]=cargo-x@1 is a name, not arithmetic
set -o pipefail

# The list of binaries (`cargo install`ed with cargo-green) and their parameters.
#
# Usage: source $0        #=> defines: nvs oks nvs_args toolchain, bin_envs() as_install() slugify() pick_binary()
# Usage:        $0 json   #=> JSON array of the binaries to run in CI (the matrix of .github/workflows/clis.yml)
# Usage:        $0 list   #=> One name@version per line, for the binaries to run in CI
#
# Per binary:
#   nvs[i]        name@version (@main / @master for git installs)
#   oks[i]        ok: builds | ko: doesn't build | [ok]D: ok|ko but old: shows too many cfg warnings | Ok: takes >=8min in CI | 0k: ok but redundant in corpus
#   nvs_args[i]   extra `cargo install` args
#   toolchain[i]  optional pinned toolchain
#   bin_envs()    env vars to set for that binary (KEY=VALUE lines)

binaries_repo_root=$(realpath "$(dirname "$(dirname "${BASH_SOURCE[0]}")")")
source "$binaries_repo_root"/hack/ck.sh

# ok: builds | ko: doesn't build | [ok]D: ok|ko but old: shows too many cfg warnings | Ok: takes >=8min in CI | 0k: ok but redundant in corpus
declare -a nvs oks nvs_args toolchain
   i=0  ; nvs[i]=buildxargs@master;           oks[i]=ok; nvs_args[i]='--git https://github.com/fenollp/buildxargs.git'
((i+=1)); nvs[i]=cargo-audit@0.22.0;          oks[i]=0k; nvs_args[i]='--features=fix' # Flaky and slow
((i+=1)); nvs[i]=cargo-deny@0.18.5;           oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=cargo-fuzz@0.13.1;           oks[i]=ok; nvs_args[i]=''
((i+=1)); nvs[i]=cargo-green@main;            oks[i]=ok; nvs_args[i]='--git https://github.com/fenollp/supergreen.git --branch=main cargo-green'
((i+=1)); nvs[i]=cargo-llvm-cov@0.6.21;       oks[i]=ok; nvs_args[i]=''
((i+=1)); nvs[i]=cargo-nextest@0.9.114;       oks[i]=ok; nvs_args[i]=''
((i+=1)); nvs[i]=cross@0.2.5;                 oks[i]=ok; nvs_args[i]='--git https://github.com/cross-rs/cross.git --rev=49cd054de9b832dfc11a4895c72b0aef533b5c6a --bin=cross' # Pinned on 2025/12/03
((i+=1)); nvs[i]=dbcc@2.2.1;                  oks[i]=oD; nvs_args[i]=''
((i+=1)); nvs[i]=diesel_cli@2.3.4;            oks[i]=ok; nvs_args[i]='--no-default-features --features=postgres'
((i+=1)); nvs[i]=hickory-dns@0.26.0-alpha.1;  oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=mussh@3.1.3;                 oks[i]=oD; nvs_args[i]=''
((i+=1)); nvs[i]=ntpd@1.7.1;                  oks[i]=ok; nvs_args[i]='--bin=ntp-daemon'
((i+=1)); nvs[i]=qcow2-rs@0.1.6;              oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=ripgrep@15.1.0;              oks[i]=ok; nvs_args[i]=''
((i+=1)); nvs[i]=rublk@0.2.13;                oks[i]=ok; nvs_args[i]=''
((i+=1)); nvs[i]=shpool@0.9.3;                oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=topiary-cli@0.7.3;           oks[i]=Ok; nvs_args[i]=''

#cdylib
((i+=1)); nvs[i]=statehub@0.14.10;            oks[i]=kD; nvs_args[i]='' # Flaky builds + non-hermetic CARGOGREEN_SET_ENVS='VERGEN_CARGO_TARGET_TRIPLE,VERGEN_BUILD_SEMVER'
((i+=1)); nvs[i]=code_reload@main             oks[i]=ko; nvs_args[i]='--git https://github.com/alordash/code_reload.git --rev=fc16bd2102ea1b59f55563923d6c161684230950 simple' # BUG? doesnt set extrafn
((i+=1)); nvs[i]=stu@0.7.5;                   oks[i]=0k; nvs_args[i]=''

((i+=1)); nvs[i]=torrust-index@4.0.0-develop; oks[i]=0k; nvs_args[i]='--git https://github.com/torrust/torrust-index.git --rev=a401c0c62867a7abbf2eee0ca4e7324ab89a1af0 --bin=torrust-index' # Pinned on 2026/04/23
((i+=1)); nvs[i]=cargo-authors@0.5.5;         oks[i]=ok; nvs_args[i]=''
((i+=1)); nvs[i]=vixargs@0.1.0;               oks[i]=ok; nvs_args[i]=''
((i+=1)); nvs[i]=cargo-config2@0.1.39;        oks[i]=ok; nvs_args[i]='--example=get'

# GTK+3
((i+=1)); nvs[i]=rapidraw@main;               oks[i]=ko; nvs_args[i]='--git https://github.com/CyberTimon/RapidRAW.git --tag=v1.4.6 RapidRAW' # Pinned 2025/12/04
# Compiling rawler v0.7.1 (/home/pete/.cargo/git/checkouts/rapidraw-23a119d7e5f78018/b0c070f/src-tauri/rawler/rawler)
# Calling  git config --get remote.origin.url
# Error: Failed getting repository origin url:
# error: could not compile `rawler` (build script)
#==> no gwd + no error

#===> lets recurse up
# Calling  git config --get remote.origin.url in Some("/home/pete/.cargo/git/checkouts/rapidraw-23a119d7e5f78018/b0c070f/src-tauri/rawler/rawler")
# Calling  git config --get remote.origin.url in Some("/home/pete/.cargo/git/checkouts/rapidraw-23a119d7e5f78018/b0c070f/src-tauri/rawler")
# Calling  git config --get remote.origin.url in Some("/home/pete/.cargo/git/checkouts/rapidraw-23a119d7e5f78018/b0c070f/src-tauri")
# Using runner /usr/bin/docker
#====> we find main repo

#=====> it actually uses that first one as submodule
#     b0c070f main λ cat .gitmodules
# [submodule "src-tauri/rawler"]
# 	path = src-tauri/rawler
# 	url = https://github.com/CyberTimon/RapidRAW-DngLab
#      b0c070f main λ pwd
# /home/pete/.cargo/git/checkouts/rapidraw-23a119d7e5f78018/b0c070f
#========> patch all this up together

((i+=1)); nvs[i]=privaxy@main;                oks[i]=Ok; nvs_args[i]='--git https://github.com/Barre/privaxy.git --rev=5dad688538bc7397d71d1c9cfd9d9d53bcf68032'

((i+=1)); nvs[i]=miri@master;                 oks[i]=Ok; nvs_args[i]='--git https://github.com/rust-lang/miri.git --rev=1fe9d5ba386064c14eb517aacfa8e3d5a1acf97c'; toolchain[i]='nightly-2026-03-19' # Pinned on 2026/03/19: its rust-version
# 174 | fn make_miri_codegen_backend(sess: &Session) -> Box<dyn CodegenBackend> {
#     | ----------------------------------------------------------------------- takes 1 argument
# ...
# 285 |         config.make_codegen_backend = Some(Box::new(make_miri_codegen_backend));
#     |                                            ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ expected function that takes 2 arguments
#     |
#     = note: required for the cast from `Box<fn(&Session) -> Box<...> {make_miri_codegen_backend}>` to `Box<dyn FnOnce(&Options, &Target) -> Box<dyn CodegenBackend> + Send>`
#     = note: the full name for the type has been written to '/target/release/deps/miri-e9f47534ee52cbf9.long-type-13241406945400517937.txt'
#     = note: consider using `--verbose` to print the full type name to the console

((i+=1)); nvs[i]=zed@main;                    oks[i]=ko; nvs_args[i]='--git https://github.com/zed-industries/zed.git --tag=v1.0.0';

((i+=1)); nvs[i]=verso@main;                  oks[i]=0k; nvs_args[i]='--git https://github.com/versotile-org/verso.git --rev eb719bdd6c7b verso' # Pinned on 2025/12/03
((i+=1)); nvs[i]=cargo-udeps@0.1.60;          oks[i]=0k; nvs_args[i]=''

((i+=1)); nvs[i]=a-mir-formality@main;        oks[i]=ok; nvs_args[i]='--git https://github.com/rust-lang/a-mir-formality.git --rev=3fc2f38319bb729fbf2f59c38e15e23a9b774716 a-mir-formality' # Pinned 2025/12/03

((i+=1)); nvs[i]=kani-verifier@0.66.0;        oks[i]=ok; nvs_args[i]='--bin=cargo-kani --bin=kani'

((i+=1)); nvs[i]=CreuSAT@master;              oks[i]=ok; nvs_args[i]='--git https://github.com/sarsko/creusat.git --rev=0758fe729d52d8289f3db3508940662e2969ec97' # Pinned on 2025/12/03

((i+=1)); nvs[i]=cargo-make@0.37.24;          oks[i]=ok; nvs_args[i]='--bin=cargo-make'

#rust-toolchain.toml
((i+=1)); nvs[i]=coccinelleforrust@main;      oks[i]=Ko; nvs_args[i]='--git https://gitlab.inria.fr/coccinelle/coccinelleforrust.git --rev=50612e285' # Pinned on 2025/12/03 # Dirty ra_ap_stdx v0.0.312: the environment variable CI changed
((i+=1)); nvs[i]=edit@main;                   oks[i]=ok; nvs_args[i]='--git https://github.com/microsoft/edit --tag=v1.2.1 edit'; toolchain[i]='nightly-2026-03-16' # Pinned 2025/12/04
((i+=1)); nvs[i]=pyrefly@main;                oks[i]=Ok; nvs_args[i]='--git https://github.com/facebook/pyrefly --tag=0.44.0'; toolchain[i]='nightly-2025-09-14' # from its rust-toolchain.toml

((i+=1)); nvs[i]=ipa@main;                    oks[i]=Ok; nvs_args[i]='--git https://github.com/seekbytes/IPA.git --rev=3094f92' # Pinned on 2025/12/04

((i+=1)); nvs[i]=cargo-tally@1.0.71;          oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=cargo-mutants@25.3.1;        oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=binsider@0.3.0;              oks[i]=0k; nvs_args[i]=''

((i+=1)); nvs[i]=gifski@1.34.0;               oks[i]=ok; nvs_args[i]=''

#TODO: not a cli but try users of https://github.com/dtolnay/watt `./hack/find.sh rev watt` (no results)
#TODO: play with cargo flags: lto (embeds bitcode)
#TODO: allowlist non-busting rustc flags => se about this cache key
#TODO: test cargo -vv build -> test -> build and look for "Dirty", expect none

((i+=1)); nvs[i]=nanometers@master;           oks[i]=Ok; nvs_args[i]='--git https://github.com/aizcutei/nanometers.git --rev=ca11bbbead --features=eframe/x11,eframe/wayland' # Pinned 2025/12/04 # eframe without default features has winit build for no Linux backend
# error: The platform you're compiling for is not supported by winit
# Maybe on targets? wasm32-unknown-unknown [target.aarch64-apple-darwin] [target.x86_64-apple-darwin]

# TODO: https://belmoussaoui.com/blog/8-how-to-flatpak-a-rust-application/

((i+=1)); nvs[i]=uv@main;                     oks[i]=Ok; nvs_args[i]='--git https://github.com/astral-sh/uv.git --rev=2748dce --bin=uv'; toolchain[i]='1.91'

((i+=1)); nvs[i]=flamegraph@0.6.10;           oks[i]=0k; nvs_args[i]='--bin=flamegraph'

((i+=1)); nvs[i]=qair@main;                   oks[i]=ok; nvs_args[i]='--git https://codeberg.org/willempx/qair.git --tag=0.7.0'; toolchain[i]='1.78.0' # Pinned 2020/06/14

((i+=1)); nvs[i]=rusty-man@master;            oks[i]=ko; nvs_args[i]='--git https://git.sr.ht/~ireas/rusty-man --tag=v0.5.0'; toolchain[i]='1.78.0' # Pinned 2025/12/04 # BUG: error: couldn't read `src/main.rs`: No such file or directory (os error 2)

((i+=1)); nvs[i]=cargo-osdk@main;             oks[i]=ok; nvs_args[i]='--git=https://github.com/asterinas/asterinas --tag=v0.16.1'

((i+=1)); nvs[i]=fargo@main;                  oks[i]=ok; nvs_args[i]='--git https://fuchsia.googlesource.com/fargo --rev=a7d967b'; toolchain[i]='1.78.0' # Pinned 2025/12/04

# Keeps README's minimum rust version true
((i+=1)); nvs[i]=fd-find@main;                oks[i]=ok; nvs_args[i]='--git https://github.com/sharkdp/fd.git --tag=v7.3.0'; toolchain[i]='1.33.0' # Not from crates.io: this cargo then ignores Cargo.lock. Pinned 2026/12/12

((i+=1)); nvs[i]=harper-ls@master;            oks[i]=ok; nvs_args[i]='--git https://github.com/Automattic/harper.git --tag=v1.1.0' # Pinned 2025/12/04

#zstd
((i+=1)); nvs[i]=sccache@0.12.0;              oks[i]=0k; nvs_args[i]=''

((i+=1)); nvs[i]=gst-plugin-webrtc-signalling@main; oks[i]=ok; nvs_args[i]='--git https://gitlab.freedesktop.org/gstreamer/gst-plugins-rs --tag=gstreamer-1.29.1' # Pinned on 2026/03/21
((i+=1)); nvs[i]=cargo-c@0.10.18+cargo-0.92.0;oks[i]=0k; nvs_args[i]='--bin=cargo-cbuild'

# Depends on https://lib.rs/crates/nvml-wrapper and on https://github.com/nagisa/rust_libloading
((i+=1)); nvs[i]=bottom@0.11.4;               oks[i]=ok; nvs_args[i]=''

((i+=1)); nvs[i]=alacritty@0.17.0;            oks[i]=ok; nvs_args[i]=''

((i+=1)); nvs[i]=cargo-rail@0.1.0;            oks[i]=0k; nvs_args[i]=''

((i+=1)); nvs[i]=crater@master;               oks[i]=Ok; nvs_args[i]='--git https://github.com/rust-lang/crater --rev=102a0c7b0e4298e7f21c8e177120b6e143409d63'

((i+=1)); nvs[i]=jxl_cli@main;                oks[i]=ok; nvs_args[i]='--git https://github.com/libjxl/jxl-rs.git --rev=dcefbcf7021e79f3efabc5d91cbd26077e5ed02c jxl_cli' # Pinned 2026/12/02

((i+=1)); nvs[i]=tract@0.22.1;                oks[i]=ok; nvs_args[i]=''

((i+=1)); nvs[i]=crosvm@main;                  oks[i]=ok; nvs_args[i]='--git https://github.com/google/crosvm.git --rev=fd7b51fb924df7968e834051382076746cc5e03b crosvm' # Pinned 2026/12/03

((i+=1)); nvs[i]=rqbit@9.1.0;                  oks[i]=Ok; nvs_args[i]=''
# Takes 76min: too slow for CI (spidior below tests the same)
# librqbit's build script runs `npm install && npm run build` for its `webui` feature, writing webui/node_modules then webui/dist into its sources,
# that its lib then include_str!s: sources must be writable and what the build script writes there must reach rustc
# (CARGOGREEN_PKG_LIBRQBIT_NETWORK=true and npm get it this far; without the written sources reaching rustc:)
#   error: couldn't read `/usr/local/cargo/registry/src/index.crates.io-1949cf8c6b5b557f/librqbit-9.1.0/src/http_api/../../webui/dist/index.html`: No such file or directory (os error 2)
#     --> /usr/local/cargo/registry/src/index.crates.io-1949cf8c6b5b557f/librqbit-9.1.0/src/http_api/webui.rs:10:21

((i+=1)); nvs[i]=spidior@0.2.2;                oks[i]=ok; nvs_args[i]='' # Has a lockfile, unlike emulator_8086@master which did the same

# From TODO.md and links around the repo (2026/12/04)
((i+=1)); nvs[i]=cargo-lambda@1.9.2;           oks[i]=Ok; nvs_args[i]=''; toolchain[i]='1.99.1' # A dependency requires a newer rustc
((i+=1)); nvs[i]=meilisearch-importer@0.2.4;   oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=wargo@0.5.0;                  oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=cargo-machete@0.10.1;         oks[i]=0k; nvs_args[i]=''; toolchain[i]='1.99.1' # Uses `Path::is_empty`
((i+=1)); nvs[i]=trippy@0.13.0;                oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=probe-rs-tools@0.32.0;        oks[i]=Ok; nvs_args[i]=''
((i+=1)); nvs[i]=xbuild@0.2.0;                 oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=stratisd@3.9.4;               oks[i]=Ok; nvs_args[i]=''
((i+=1)); nvs[i]=cargo-hack@0.6.47;            oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=coreutils@0.13.0;             oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=aati@0.12.3;                  oks[i]=ok; nvs_args[i]=''
((i+=1)); nvs[i]=cargo-criterion@1.1.0;        oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=cratery@1.11.1;               oks[i]=Ok; nvs_args[i]=''
((i+=1)); nvs[i]=pbcli@2.10.0;                 oks[i]=Ok; nvs_args[i]=''
((i+=1)); nvs[i]=rmd@0.5.3;                    oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=rustup-mirror@0.12.0;         oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=s3m@0.25.0;                   oks[i]=Ok; nvs_args[i]=''; toolchain[i]='1.99.1' # Uses `result_option_map_or_default`
((i+=1)); nvs[i]=cargo-sonic@0.2.1;            oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=hfile@0.5.2;                  oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=yayo@0.2.7;                   oks[i]=ok; nvs_args[i]=''
((i+=1)); nvs[i]=mediafire_rs@0.2.3;           oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=epanet-rs@0.2.3;              oks[i]=ok; nvs_args[i]=''
((i+=1)); nvs[i]=semwave@0.6.2;                oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=vectorcraft@0.1.2;            oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=cargo-with@0.3.2;             oks[i]=ok; nvs_args[i]=''
((i+=1)); nvs[i]=cargo-chef@0.1.78;            oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=cargo-bloat@0.12.1;           oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=cargo-zigbuild@0.24.1;        oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=cargo-supply-chain@0.3.8;     oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=cargo-remote@0.2.0;           oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=cargo-ft@0.3.0;               oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=prqlc@0.13.14;                oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=distrustc@0.1.0;              oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=cve-rs@0.7.0;                 oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=toml-merge@0.2.0;             oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=cargo-resources@1.4.1;        oks[i]=0k; nvs_args[i]=''
((i+=1)); nvs[i]=doggy@main;                   oks[i]=Ok; nvs_args[i]='--git https://github.com/pyaillet/doggy.git --rev=182a2cfb02d7c43934a5ad988ff88573af435ec4 doggy' # Pinned 2024/05/17
((i+=1)); nvs[i]=plotextract@main;             oks[i]=Ok; nvs_args[i]='--git https://github.com/rajatmo/plotextract.git --rev=9a794b41e09ed80fcb2ac123342b14a3559bbb96 plotextract'; toolchain[i]='1.99.1' # Requires rustc 1.95
((i+=1)); nvs[i]=awer@master;                  oks[i]=ok; nvs_args[i]='--git https://github.com/Gnurou/awer.git --rev=5c306664ed9a87e37b86b1cf0ab4206d5fe53317 awer' # Pinned 2025/09/27

# From TODO.md too: these fail, each with why then what (2026/12/09)
((i+=1)); nvs[i]=songrec@0.8.4;                oks[i]=ko; nvs_args[i]='--no-default-features -F gui,ffmpeg,pulse,mpris'
# libspa-sys' build script needs libpipewire-0.3, missing from the image (CARGOGREEN_ADD_APT lacks `libpipewire-0.3-dev`)
#   > PKG_CONFIG_ALLOW_SYSTEM_CFLAGS=1 pkg-config --libs --cflags libpipewire-0.3 'libpipewire-0.3 >= 0.3'
#     Package libpipewire-0.3 was not found in the pkg-config search path.
#   The system library `libpipewire-0.3` required by crate `libspa-sys` was not found.
((i+=1)); nvs[i]=cargo-wdk@0.2.0;              oks[i]=ko; nvs_args[i]=''
# Builds for Windows only: windows-future's bindings are cfg'd out on Linux
#   error[E0425]: cannot find function `marshaler` in module `windows_core::imp`
#    --> windows-future-0.3.2/src/bindings.rs:752:470
#   error[E0425]: cannot find function `submit` in crate `windows_threading`
#    --> windows-future-0.3.2/src/async_spawn.rs:264:28
#   error: aborting due to 16 previous errors
((i+=1)); nvs[i]=zizmor@1.33.1;                oks[i]=ko; nvs_args[i]=''; toolchain[i]='1.99.1' # Dependencies require a newer rustc
# tikv-jemalloc-sys' build script runs `make`, missing from the image (CARGOGREEN_ADD_APT lacks `make`)
#   running: cd "/target/release/build/tikv-jemalloc-sys-8158094535280c7a/out/build" && "make" "-j" "1"
#   thread 'main' panicked at tikv-jemalloc-sys-0.7.1+5.3.1-0-g81034ce1f1373e37dc865038e1bc8eeecf559ce8/build.rs:437:19:
#   failed to execute command: No such file or directory (os error 2)
((i+=1)); nvs[i]=voila@3.4.0;                  oks[i]=ko; nvs_args[i]=''; toolchain[i]='nightly-2021-11-14' # Published 2021/11/14
# Needs `#![feature(once_cell)]`. That nightly's cargo can't read today's index
#   error: could not find `voila@3.4.0` in registry `crates-io` with version `*`
((i+=1)); nvs[i]=rqbit@9.1.0;                  oks[i]=ko; nvs_args[i]=''
# librqbit's build script runs `npm install && npm run build` for its `webui` feature: no npm in the image, and RUNs have no network to fetch packages
#   thread 'main' (7) panicked at librqbit-9.1.0/build.rs:52:37:
#   called `Result::unwrap()` on an `Err` value: "npm install" failed
#   stderr: sh: 1: npm: not found
((i+=1)); nvs[i]=crabz@0.10.1;                 oks[i]=ko; nvs_args[i]=''
# libz-ng-sys' and libz-sys' build scripts run cmake, which finds no `make` in the image (CARGOGREEN_ADD_APT has `cmake`, lacks `make`)
#   CMake Error: CMake was unable to find a build program corresponding to "Unix Makefiles".  CMAKE_MAKE_PROGRAM is not set.  You probably need to select a different build tool.
#   thread 'main' (7) panicked at cmake-0.1.58/src/lib.rs:1132:5:
#   command did not execute successfully, got: exit status: 1
((i+=1)); nvs[i]=lychee@0.24.2;                oks[i]=ko; nvs_args[i]=''
# Its build script runs `git` for the commit date: no git in the image (CARGOGREEN_ADD_APT lacks `git`)
#   thread 'main' (8) panicked at lychee-0.24.2/build.rs:19:10:
#   Error while trying to determine latest commit date: Os { code: 2, kind: NotFound, message: "No such file or directory" }
((i+=1)); nvs[i]=cargo-bpf@2.3.0;              oks[i]=ko; nvs_args[i]=''
# bpf-sys' build script needs pkg-config and libclang, missing from the image (CARGOGREEN_ADD_APT lacks `libclang-dev,pkg-config`)
#   make: pkg-config: No such file or directory
#   thread 'main' (7) panicked at bindgen-0.59.2/src/lib.rs:2144:31:
#   Unable to find libclang: "couldn't find any valid shared libraries matching: ['libclang.so', 'libclang-*.so', 'libclang.so.*', 'libclang-*.so.*'], set the `LIBCLANG_PATH` environment variable to a path where one of these files can be found (invalid: [])"
((i+=1)); nvs[i]=canister@0.1.0;               oks[i]=ko; nvs_args[i]=''
# Its dependencies were yanked
#   error: failed to compile `canister v0.1.0`
#   Caused by:
#   failed to select a version for the requirement `zeroize = "^0.4"`
#     version 0.4.0 is yanked
#     version 0.4.1 is yanked
#     version 0.4.2 is yanked
#   required by package `abscissa v0.0.6`      ... which satisfies dependency `abscissa = "^0.0.6"` of package `canister v0.1.0`
((i+=1)); nvs[i]=cargo@0.101.0;                oks[i]=ko; nvs_args[i]=''; toolchain[i]='1.99.1' # Requires rustc 1.98
# openssl-sys' build script finds neither pkg-config nor OpenSSL in the image (CARGOGREEN_ADD_APT lacks `libssl-dev,pkg-config`)
#   Could not find directory of OpenSSL installation, and this `-sys` crate cannot
#   proceed without this knowledge.
#   It looks like you're compiling on Linux and also targeting Linux. Currently this
#   requires the `pkg-config` utility to find OpenSSL but unfortunately `pkg-config`
#   could not be found. If you have OpenSSL installed you can likely fix this by
#   installing `pkg-config`.
((i+=1)); nvs[i]=duplicate-checker@2.1.0;      oks[i]=ko; nvs_args[i]=''
# Its build script writes shell completions (.bash_completion.d/, .zfunc/) into its sources, which cargo-green mounts read-only (as for rapidraw)
#   thread 'main' (7) panicked at duplicate-checker-2.1.0/build.rs:10:27:
#   called `Result::unwrap()` on an `Err` value: Os { code: 30, kind: ReadOnlyFilesystem, message: "Read-only file system" }
((i+=1)); nvs[i]=muid@0.1.11;                  oks[i]=ko; nvs_args[i]=''; toolchain[i]='nightly-2020-09-11' # Published 2020/09/11
# Uses `#![feature]`. That nightly's cargo can't read today's index
#   error: could not find `muid@0.1.11` in registry `https://github.com/rust-lang/crates.io-index` with version `*`
((i+=1)); nvs[i]=pw@1.1.0;                     oks[i]=ko; nvs_args[i]=''; toolchain[i]='1.42.0' # Published 2020/03/18
# rustc-serialize 0.3.24 no longer compiles. That cargo can't read today's index
#   error: could not find `pw@1.1.0` in registry `https://github.com/rust-lang/crates.io-index`
((i+=1)); nvs[i]=defaults-rs@1.2.2;            oks[i]=ko; nvs_args[i]=''
# Builds for macOS only: links to CoreFoundation
#   error: linking with `cc` failed: exit status: 1
#   = note: rust-lld: error: undefined symbol: CFStringGetCStringPtr
#           rust-lld: error: undefined symbol: CFRelease
#           rust-lld: error: undefined symbol: CFGetTypeID
((i+=1)); nvs[i]=iggy-cli@0.15.0;              oks[i]=ko; nvs_args[i]=''
# Requires a newer rustc than CI's stable
#   error: cannot install package `iggy-cli 0.15.0`, it requires rustc 1.95 or newer, while the currently active rustc version is 1.94.0
((i+=1)); nvs[i]=cargo-maelstrom@0.14.0;       oks[i]=ko; nvs_args[i]=''
# BUG: maelstrom-client-base's build script runs protoc-bin-vendored's `bin/protoc`, found via that crate's `env!("CARGO_MANIFEST_DIR")`: that dependency's sources are not mounted when running the build script (its .crate does ship bin/protoc)
#   thread 'main' (8) panicked at protoc-bin-vendored-linux-x86_64-3.1.0/src/lib.rs:20:5:
#   internal: protoc not found /usr/local/cargo/registry/src/index.crates.io-1949cf8c6b5b557f/protoc-bin-vendored-linux-x86_64-3.1.0/bin/protoc
((i+=1)); nvs[i]=criu-image-streamer@master;   oks[i]=ko; nvs_args[i]='--git https://github.com/checkpoint-restore/criu-image-streamer.git --rev=1bb35f0e86d24db19684d2ee0ed06e633b1c5190 criu-image-streamer' # Pinned 2026/12/03
# protoc runs but can't find google/protobuf's .proto files (CARGOGREEN_ADD_APT has `protobuf-compiler`, lacks `libprotobuf-dev`)
#   thread 'main' (7) panicked at build.rs:31:10:
#   Failed to generate protobuf wrappers for ./proto/criu/*.proto: Custom { kind: Other, error: "protoc failed: google/protobuf/descriptor.proto: File not found.
#   opts.proto:9:1: Import "google/protobuf/descriptor.proto" was not found or had errors.
#   opts.proto:21:8: "google.protobuf.FieldOptions" is not defined.
#   tun.proto:9:1: Import "opts.proto" was not found or had errors.
((i+=1)); nvs[i]=charon@main;                  oks[i]=ko; nvs_args[i]='--git https://github.com/AeneasVerif/charon.git --rev=f004304265485e8951955a6cac2c30eac185ce17 charon' # Pinned 2026/12/04
# libspecr (a git dependency) needs nightly: `#![feature]`, and a newer `Step` trait. Built here with stable
#   error[E0554]: `#![feature]` may not be used on the stable release channel
#     --> /usr/local/cargo/git/checkouts/specr-e3093876d0898a68/1ff69f1/libspecr/src/lib.rs:10:1
#      | #![feature(try_trait_v2_residual)]
#   error[E0407]: method `forward_overflowing` is not a member of trait `Step`
#     --> /usr/local/cargo/git/checkouts/specr-e3093876d0898a68/1ff69f1/libspecr/src/int/step.rs:21:5
#   error[E0407]: method `backward_overflowing` is not a member of trait `Step`
#     --> /usr/local/cargo/git/checkouts/specr-e3093876d0898a68/1ff69f1/libspecr/src/int/step.rs:25:5
#   error: aborting due to 8 previous errors
((i+=1)); nvs[i]=wezterm@main;                 oks[i]=ko; nvs_args[i]='--git https://github.com/wezterm/wezterm.git --rev=a8bf87e5bcb1135161cb7a86d4e1451ce5c61f38 wezterm' # Pinned 2026/12/04
# openssl-sys' build script finds neither pkg-config nor OpenSSL in the image (CARGOGREEN_ADD_APT lacks `libssl-dev,pkg-config`)
#   Could not find directory of OpenSSL installation, and this `-sys` crate cannot
#   proceed without this knowledge.
#   It looks like you're compiling on Linux and also targeting Linux. Currently this
#   requires the `pkg-config` utility to find OpenSSL but unfortunately `pkg-config`
#   could not be found. If you have OpenSSL installed you can likely fix this by
#   installing `pkg-config`.
((i+=1)); nvs[i]=nydus@master;                 oks[i]=ko; nvs_args[i]='--git https://github.com/dragonflyoss/nydus.git --rev=6f990faa110ad37d829d4305bd6ee7b27bd6f7ff nydus' # Pinned 2026/12/04
# libz-ng-sys' build script runs cmake, missing from the image (no bin_envs: CARGOGREEN_ADD_APT lacks `cmake,make`)
#   running: cd "/target/release/build/libz-ng-sys-d4a2afd406f0974c/out/build" && CMAKE_PREFIX_PATH="" LC_ALL="C" "cmake" ".../libz-ng-sys-1.1.29/src/zlib-ng" ...
#   thread 'main' (7) panicked at cmake-0.1.58/src/lib.rs:1132:5:
#   failed to execute command: No such file or directory (os error 2)
#   is `cmake` not installed?
((i+=1)); nvs[i]=symphonia-play@master;        oks[i]=ko; nvs_args[i]='--git https://github.com/pdeljanov/Symphonia.git --rev=512451e5b6bd9ed3d558b2876bd18106c5e48ac8 symphonia-play' # Pinned 2026/12/01
# Links to PulseAudio, missing from the image (no bin_envs: CARGOGREEN_ADD_APT lacks `libpulse-dev`)
#   error: linking with `cc` failed: exit status: 1
#     = note: rust-lld: error: unable to find library -l:libpulse-simple.so.0
#             rust-lld: error: unable to find library -l:libpulse.so.0
((i+=1)); nvs[i]=solidcraft@main;              oks[i]=ko; nvs_args[i]='--git https://github.com/tangency-labs/solidcraft.git --tag=v0.54.1 solidcraft'; toolchain[i]='1.99.1' # Pinned 2026/12/04
# Its bin's Containerfile is too big for BuildKit (moby/buildkit#6097): 937 of 938 crates build
#   E solidcraft 0.54.1 c6ddd4cc153e9bb0
#     .../release/solidcraft-c6ddd4cc153e9bb0.Dockerfile (4MiB) is too big for BuildKit to build:
#     its gRPC messages are capped at 16MiB, and sending a Containerfile takes ~4 times its size.
#     Runner failed to build: failed to solve: ResourceExhausted: trying to send message larger than max (18401170 vs. 16777216)

# Cross compilation
((i+=1)); nvs[i]=pulldown-cmark@0.13.6;        oks[i]=ok; nvs_args[i]='--target=wasm32-wasip1' # Installs pulldown-cmark.wasm
 ((i+=1)); nvs[i]=marauder@master;             oks[i]=ok; nvs_args[i]='--git https://github.com/fenollp/reMarkable-tools.git --bin=whiteboard --tag=v0.6.0 --target=armv7-unknown-linux-musleabihf' # Pinned on 2026/07/09
#((i+=1)); nvs[i]=marauder@master;             oks[i]=ok; nvs_args[i]='--git https://github.com/fenollp/reMarkable-tools.git --bin=whiteboard --rev=49f037f --target=armv7-unknown-linux-musleabihf' # Pinned on 2026/07/09 Uses buildscriptsources

#FIXME: test with Environment: CARGO_BUILD_RUSTC_WRAPPER or RUSTC_WRAPPER  or Environment: CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER or RUSTC_WORKSPACE_WRAPPER
# => the final invocation is $RUSTC_WRAPPER $RUSTC_WORKSPACE_WRAPPER $RUSTC.

#TODO: look into "writing rust tests inside tmux sessions"

as_install() {
  local name_at_version=$1; shift
  [[ $# -eq 0 ]]
  case "$name_at_version" in
    *@main | *@master) echo "${name_at_version%@*}" ;;
    *) echo "$name_at_version" ;;
  esac
}

slugify() {
  local name_at_version=$1; shift
  [[ $# -eq 0 ]]
  sed 's%@%_%g;s%+%_%g;s%\.%-%g;s%/%%g;s%:%%g' <<<"$name_at_version"
}

# Whether CI runs this binary: only the ones that build (ok), aren't too slow (Ok) nor redundant (0k)
in_ci() {
  local i=$1; shift
  [[ $# -eq 0 ]]
  [[ "${oks[$i]:0:1}" = o ]] || return 1
  case "${nvs[$i]}" in
    cargo-green@*) return 1 ;; # Built from HEAD instead
  esac
}

# Sets picked: the index of the first binary whose name@version contains the given text
pick_binary() {
  local text=$1; shift
  [[ $# -eq 0 ]]
  picked=-1
  for i in "${!nvs[@]}"; do
    case "${nvs[$i]}" in
      *"$text"*) picked=$i; return ;;
    esac
  done
  echo "Could not match '$text' among:"
  for i in "${!nvs[@]}"; do
    echo "${nvs[$i]}" "${nvs_args[$i]}"
  done
  return 1
}

# Prints KEY=VALUE lines
bin_envs() {
  local name_at_version=$1; shift
  [[ $# -eq 0 ]]
  local envvars=()
  case "$name_at_version" in
    alacritty@*) envvars+=(CARGOGREEN_ADD_APT='cmake,g++,libfontconfig1-dev,libxcb-xfixes0-dev,libxkbcommon-dev,pkg-config,python3') ;; # From https://github.com/alacritty/alacritty/blob/94e7c8874e526b1e67b349d9ba30ddf81669119e/INSTALL.md#debianubuntu
    awer@*) envvars+=(CARGOGREEN_ADD_APT='libsdl2-dev,pkg-config') ;;
    bottom@*) envvars+=(CARGOGREEN_SET_ENVS='GITHUB_SHA'); envvars+=(GITHUB_SHA=) ;; # "Dirty bottom v0.11.4: the environment variable GITHUB_SHA changed"
    cargo-authors@*) envvars+=(CARGOGREEN_ADD_APT='libcurl4-openssl-dev,libssl-dev(=3.5.10-1~deb13u1),pkg-config') ;;
    cargo-bpf@*) envvars+=(CARGOGREEN_ADD_APT='libelf-dev,make,zlib1g-dev') ;;
    cargo-c@*) envvars+=(CARGOGREEN_ADD_APT='libcurl4-openssl-dev,libssl-dev(=3.5.10-1~deb13u1),pkg-config') ;;
    cargo-llvm-cov@*) envvars+=(CARGOGREEN_COMPONENTS='llvm-tools-preview') ;;
    cargo-maelstrom@*) envvars+=(CARGOGREEN_ADD_APT='libssl-dev,pkg-config') ;;
    cargo-udeps@*) envvars+=(CARGOGREEN_ADD_APT='libcurl4-openssl-dev,libssl-dev(>=3.5),pkg-config,zlib1g-dev') ;;
    coccinelleforrust@*) envvars+=(CARGOGREEN_ADD_APT='python3-dev') ;;
    crabz@*) envvars+=(CARGOGREEN_ADD_APT='cmake') ;;
    crater@*) envvars+=(CARGOGREEN_ADD_APT='build-essential,ca-certificates,cmake,curl,git,libsqlite3-dev,libssh2-1-dev,libssl-dev,pkg-config,zlib1g-dev') ;; # From https://github.com/rust-lang/crater/blob/102a0c7b0e4298e7f21c8e177120b6e143409d63/Dockerfile#L11-L18
    crosvm@*) envvars+=(CARGOGREEN_ADD_APT='clang,g++,gcc,libcap-dev,libclang-dev,libdbus-1-dev,libdrm-dev,libepoxy-dev,libglib2.0-dev,libslirp-dev,libssl-dev,libva-dev,libwayland-dev,libxext-dev,make,meson,nasm,ninja-build,pkg-config,protobuf-compiler,python3,wayland-protocols') ;; # From https://github.com/google/crosvm/blob/fd7b51fb924df7968e834051382076746cc5e03b/tools/deps/install-x86_64-debs

    cratery@*) envvars+=(CARGOGREEN_ADD_APT='git') ;; # Its build.rs sets GIT_HASH from `git rev-parse HEAD`, even when that fails
    criu-image-streamer@*) envvars+=(CARGOGREEN_ADD_APT='protobuf-compiler') ;;
    diesel_cli@*) envvars+=(CARGOGREEN_ADD_APT='libpq-dev') ;;
    marauder@*) envvars+=(CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER='arm-linux-gnueabihf-gcc'); envvars+=(CARGOGREEN_ADD_APT='gcc-arm-linux-gnueabihf,libc6-dev-armhf-cross,protobuf-compiler(>=3.6)') ;; # ; envvars+=(CARGOGREEN_EXPERIMENT='buildscriptsources') ;;
    mediafire_rs@*) envvars+=(CARGOGREEN_ADD_APT='libssl-dev,pkg-config') ;;
    miri@*) envvars+=(CARGOGREEN_COMPONENTS='llvm-tools-preview,rust-src,rustc-dev'); envvars+=(CARGOGREEN_ADD_APT='build-essential') ;;
    muid@*) envvars+=(DIFFICULTY=1); envvars+=(CARGOGREEN_SET_ENVS=DIFFICULTY) ;; # Its build.rs requires it, no value documented
    mussh@*) envvars+=(CARGOGREEN_ADD_APT='libsqlite3-dev,libssl-dev(=3.5.10-1~deb13u1),pkg-config,zlib1g-dev') ;;
    nanometers@*) envvars+=(CARGOGREEN_ADD_APT='libwayland-dev,libglib2.0-dev,libdbus-1-dev,libpangocairo-1.0-0,libasound2-dev,libcairo2-dev,libpango-1.0-0,libpango1.0-dev,libssl-dev(>=3.5),libxcb-render0-dev,libxcb-shape0-dev,libxcb-xfixes0-dev,libxkbcommon-dev,libx11-dev,libxcursor-dev,libxcb1-dev,libxi-dev,libxkbcommon-x11-dev,xvfb') ;;
    ntpd@*) envvars+=(NTPD_RS_GIT_REV=c7945250c378f65f65b2a75748132edf75063b3b); envvars+=(NTPD_RS_GIT_DATE=2025-05-09) ;; # Any commit, just fixed + Time of commit
    pbcli@*) envvars+=(CARGOGREEN_ADD_APT='make,perl'); envvars+=(CARGOGREEN_EXPERIMENT='buildscriptsources,finalpathnonprimary') ;; # openssl-src's sources are read by openssl-sys' build script
    privaxy@*) envvars+=(CARGOGREEN_ADD_APT='build-essential,libayatana-appindicator3-dev,libgtk-3-dev,librsvg2-dev,libsoup2.4-dev,libssl-dev(>=3.5),pkg-config') ; envvars+=(CARGOGREEN_EXPERIMENT='buildscriptsources,finalpathnonprimary') ;; # openssl-src's sources are read by openssl-sys' build script
    pyrefly@*) envvars+=(CARGOGREEN_ADD_APT='make') ;;
    rapidraw@*) envvars+=(CARGOGREEN_ADD_APT='g++,libgtk-3-dev,libjavascriptcoregtk-4.1-dev,libsoup-3.0-dev,libssl-dev=3.5.5-1~deb13u2,libwebkit2gtk-4.1-dev') ;;
    rqbit@*) envvars+=(CARGOGREEN_ADD_APT='libssl-dev,npm,pkg-config'); envvars+=(CARGOGREEN_PKG_LIBRQBIT_NETWORK=true); envvars+=(CARGOGREEN_PKG_LIBRQBIT_WRITABLE=true) ;; # Its build.rs runs `npm install` then `npm run build` in its sources, for the webui feature
    rublk@*) envvars+=(CARGOGREEN_ADD_APT='libclang-dev') ;;
    sccache@*) envvars+=(CARGOGREEN_ADD_APT='libssl-dev(>=3.5),pkg-config,zlib1g-dev') ;;
    spidior@*) envvars+=(CARGOGREEN_PKG_SPIDIOR_WRITABLE=true) ;; # Its build.rs has lalrpop write its parsers next to their grammars, in its sources
    songrec@*) envvars+=(CARGOGREEN_ADD_APT='libasound2-dev,libdbus-1-dev,libgtk-4-dev,libpulse-dev,pkg-config') ;;
    stratisd@*) envvars+=(CARGOGREEN_ADD_APT='clang,libblkid-dev,libclang-dev,libcryptsetup-dev,libdbus-1-dev,libdevmapper-dev,libudev-dev,pkg-config') ;;
    torrust-index@*) envvars+=(CARGOGREEN_ADD_APT='libssl-dev(>=3.5),pkg-config,zlib1g-dev') ;;
    uv@*) envvars+=(CARGOGREEN_ADD_APT='make') ;;
    xbuild@*) envvars+=(CARGOGREEN_ADD_APT='libssl-dev,pkg-config') ;;
    zed@*) envvars+=(CARGOGREEN_ADD_APT='build-essential,clang,cmake,curl,elfutils,g++,gcc,gettext-base,git,jq,libasound2-dev,libfontconfig-dev,libgit2-dev,libglib2.0-dev,libsqlite3-dev,libssl-dev(>=3.5),libva-dev,libvulkan1,libwayland-dev,libx11-xcb-dev,libxkbcommon-x11-dev,libzstd-dev,lld,llvm,make,musl-dev,musl-tools,pipewire,protobuf-compiler,xdg-desktop-portal') ;; # From https://github.com/zed-industries/zed/blob/v0.233.10/script/linux#L25-L52
    *) ;;
  esac
  [[ ${#envvars[@]} -eq 0 ]] || printf '%s\n' "${envvars[@]}"
}

binaries_json() {
  for i in "${!nvs[@]}"; do
    in_ci "$i" || continue
    local nv=${nvs[$i]} cargo=cargo
    [[ "${toolchain[$i]:-}" = '' ]] || cargo="cargo +${toolchain[$i]}"
    local envs; envs=$(bin_envs "$nv" | jq -Rn '[inputs | select(length > 0) | capture("^(?<k>[^=]+)=(?<v>.*)$") | {(.k): .v}] | add // {}')
    # Only what is not a default (args '', cargo, envs {}) and what can't be computed from nv (see clis.sh)
    local obj; obj=$(jq -n \
      --arg nv "$nv" \
      --arg args "${nvs_args[$i]}" \
      --arg cargo "$cargo" \
      --argjson envs "$envs" \
      '{nv: $nv}
        + (if $args != "" then {args: $args} else {} end)
        + (if $cargo != "cargo" then {cargo: $cargo} else {} end)
        + (if $envs != {} then {envs: $envs} else {} end)')
    # Identifies that object, eg. to key the cache of its crates sources
    jq -c --arg sha1 "$(jq -cS . <<<"$obj" | sha1sum | cut -d' ' -f1)" '. + {sha1: $sha1}' <<<"$obj"
  done | jq -s .
}

if [[ "${BASH_SOURCE[0]}" = "$0" ]]; then
  case "${1:-}" in
    json) binaries_json ;;
    list) binaries_json | jq -r '.[].nv' ;;
    *) echo "Usage: $0 ( json | list )" ; exit 1 ;;
  esac
fi
