#!/usr/bin/env -S bash -eu
set -o pipefail

stable=1.96.0 # Closest to latest stable, as official Rust images availability permits (TODO: use rustup when image isn't yet available)
fixed=1.94.0 # Some fixed rustc version
latest=1.99.1 # FIXME: set this back to 'stable' once we support >=1.100.0 https://doc.rust-lang.org/nightly/cargo/reference/build-cache.html
nightly=nightly-2026-04-09


action__cache='actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9 # v6.1.0'
action__cache_restore='actions/cache/restore@55cc8345863c7cc4c66a329aec7e433d2d1c52a9 # v6.1.0'
action__checkout='actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1'
action__download_artifact='actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333 # v8.0.2'
action__setup_rust_toolchain='actions-rust-lang/setup-rust-toolchain@a188e68d0fd2bd36ad51dccb2b07ba6e75105f30 # v2.0.1'
action__upload_artifact='actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9 # v7.0.2'


# Our own `cargo-green` goes into a fresh directory per run, first on $PATH: never into ~/.cargo/bin,
# and runs don't swap each other's binary, whatever branch they're from.

# Sets $green_root to that directory, and puts its bin/ first on $PATH
use_fresh_green_root() {
    [[ $# -eq 0 ]]
    green_root=$(mktemp -d "${TMPDIR:-/tmp}/cargo-green.XXXXXXXX")
    export PATH=$green_root/bin:$PATH
}

# Installs there the `cargo-green` of the checkout at $repo_root. Takes more `cargo install` args.
install_green() {
    CARGO_TARGET_DIR=$repo_root/target cargo install --locked --force --root="$green_root" --path="$repo_root"/cargo-green "$@"
}

jobdef() {
    local name=$1; shift
    [[ $# -eq 0 ]]
cat <<EOF
  $name:
    runs-on: ubuntu-latest
    timeout-minutes: 30
    defaults:
      run:
        shell: bash -euo pipefail {0}
EOF
}


restore_bin() {
    [[ $# -eq 0 ]]
    cat <<EOF
    - name: Retrieve saved bin
      uses: $action__download_artifact
      with:
        name: cargo-green
        # Not the workspace: once checked out, ./cargo-green is the crate's directory
        path: /tmp/bin

    - name: Install saved bin
      shell: bash -eu {0}
      run: | # TODO: whence https://github.com/actions/download-artifact/issues/236
        chmod +x /tmp/bin/cargo-green
        /tmp/bin/cargo-green --version | grep cargo-green
        mv /tmp/bin/cargo-green ~/.cargo/bin/
EOF
}


rundeps_versions() {
    [[ $# -eq 0 ]]
    cat <<EOF
    - run: docker info
    - run: docker buildx version
    - run: docker buildx build --help
    - run: podman version || true
    - run: which cargo && cargo -Vv
    - run: which rustc && rustc -Vv
    - run: rustup show
EOF
}


cache_usage() {
    [[ $# -eq 0 ]]
#   - run: sudo du -sh /var/lib/docker || true Slow + `docker system df` is better
    cat <<EOF
    - run: docker system df
    - run: docker system df --verbose
    - run: BUILDX_BUILDER=supergreen docker buildx du | head || true
    - run: BUILDX_BUILDER=supergreen docker buildx du | tail || true
    - run: BUILDX_BUILDER=supergreen docker buildx du --verbose
EOF
}

disk_usage() {
    [[ $# -eq 0 ]]
    cat <<EOF
    - name: Target dir disk usage
      if: \${{ always() }}
      run: du -sh \$CARGO_TARGET_DIR || true
EOF
}

postcond_fresh() {
    local cargologs=$1; shift
    [[ $# -eq 0 ]]
cat <<EOF
    - name: ...doesn't recompile anything
      run: |
        err=0
        grep Finished  $cargologs
        grep Finished  $cargologs | grep -E ....s || ((err+=1))
        grep Dirty     $cargologs                 && ((err+=2))
        grep Compiling $cargologs                 && ((err+=4))
        exit \$err
EOF
}

check_bin_help_and_set_hash() {
    local root=$1; shift
    local binname=$1; shift
    [[ $# -eq 0 ]]
cat <<EOF
    - name: Check that generated binary executes and set sha256
      run: |
        ls -lha $root/bin/$binname
        file $root/bin/$binname
        $root/bin/$binname --help || true
        echo "BINHASHED=\$(sha256sum $root/bin/$binname)" >>\$GITHUB_ENV
EOF
}

check_bin_hash() {
    local root=$1; shift
    local binname=$1; shift
    [[ $# -eq 0 ]]
cat <<EOF
    - name: Check that generated binary matches sha256
      run: |
        [[ "\$BINHASHED" = "\$(sha256sum $root/bin/$binname)" ]]
EOF
}

postconds() {
    local cargologs=$1; shift
    [[ $# -eq 0 ]]
cat <<EOF
    - if: \${{ failure() }}
      name: 🔴 =means=> it's again that docker issue https://github.com/moby/buildkit/issues/5217
      run: |
        ! grep -C20 -F 'ResourceExhausted: grpc: received message larger than max' \$CARGOGREEN_LOG_PATH

    - if: \${{ failure() }}
      name: 🔴 =means=> it's this HTTP/2 code = Unavailable desc = error reading from server-- connection error-- COMPRESSION_ERROR
      run: |
        ! grep -C20 -F 'connection error: COMPRESSION_ERROR' \$CARGOGREEN_LOG_PATH

    - if: \${{ !cancelled() }}
      name: 🔴 =means=> there's some panic!s
      run: |
        ! grep -C20 -F ' panicked at ' \$CARGOGREEN_LOG_PATH

    - if: \${{ !cancelled() }}
      name: 🔴 =means=> there's some BUGs
      run: |
        ! grep -C20 -F 'BUG: ' \$CARGOGREEN_LOG_PATH

    - if: \${{ failure() }}
      name: 🔴 =means=> here's cargo's error text
      run: |
        ! grep -C20 -E '-[a-f0-9]{16} [eE]rror:' \$CARGOGREEN_LOG_PATH $cargologs

    - if: \${{ failure() }}
      name: 🔴 =means=> 429 Too Many Requests
      run: |
        ! grep -C20 -F '429 Too Many Requests' \$CARGOGREEN_LOG_PATH $cargologs

    - if: \${{ failure() }}
      name: 🔴 =means=> here's relevant logs
      run: |
        ! grep -C20 -F ' >>> ' \$CARGOGREEN_LOG_PATH

    - if: \${{ always() && env.CARGOGREEN_FINAL_PATH != '' }}
      name: 🌀 Maybe show final path diff
      run: |
        final_diff=(git --no-pager diff)
        if [[ \${{ matrix.toolchain }} != $stable ]]; then
          final_diff+=(--exit-code)
        fi
        final_diff+=(--ignore-matching-lines='^# Generated by')  # Helps not fail CI after tagging
        final_diff+=(--ignore-matching-lines=' AS rust-base$')
        final_diff+=(-- \$CARGOGREEN_FINAL_PATH)
        "\${final_diff[@]}"

    - if: \${{ failure() }}
      name: 🌀 cargo-green logs
      run: tail -n9999999 \$CARGOGREEN_LOG_PATH ; echo >\$CARGOGREEN_LOG_PATH
EOF
}


unset_action_envs() {
    [[ $# -eq 0 ]]
cat <<EOF
        unset CARGO_PROFILE_DEV_DEBUG
        unset CARGO_REGISTRIES_CRATES_IO_PROTOCOL
        unset CARGO_TERM_COLOR
        unset CARGO_UNSTABLE_SPARSE_REGISTRY
EOF
}


# Local composite action: needs the repo checked out first.
# `ghcr: true` logs in to https://github.com/fenollp/supergreen/pkgs/container/supergreen instead (read-write).
login_to_readonly_hub() {
    [[ $# -eq 0 ]]
cat <<EOF
    - uses: ./.github/actions/docker-login
      if: \${{ ! startsWith(github.ref, 'refs/heads/dependabot/') }}
      with:
        username: \${{ vars.DOCKERHUB_USERNAME }}
        password: \${{ secrets.DOCKERHUB_TOKEN }}
EOF
}


cache_cargo_fetch() {
    [[ $# -eq 0 ]]
cat <<EOF
    - name: Cache \`cargo fetch\`
      uses: $action__cache
      with:
        path: |
          ~/.cargo/registry/index/
          ~/.cargo/registry/cache/
          ~/.cargo/git/db/
        key: \${{ github.job }}-\${{ runner.os }}-cargo-deps-\${{ hashFiles('**/Cargo.lock') }}
        restore-keys: \${{ github.job }}-\${{ runner.os }}-cargo-deps-
EOF
}


bin_job() {
    [[ $# -eq 0 ]]
cat <<EOF
$(jobdef 'bin')
    steps:
    - uses: $action__checkout
      with:
        persist-credentials: false

    - uses: $action__setup_rust_toolchain
      with:
        toolchain: stable
        cache-on-failure: true
$(rundeps_versions)

$(cache_cargo_fetch)

    - name: Cache \`cargo install\`
      uses: $action__cache
      with:
        path: ~/instmp
        key: \${{ runner.os }}-cargo-install-\${{ hashFiles('**/Cargo.lock') }}
        restore-keys: |
          \${{ runner.os }}-cargo-install-

    - name: Compile HEAD cargo-green
      run: |
        CARGO_TARGET_DIR=~/instmp cargo install --locked --force --path=./cargo-green

    - uses: $action__upload_artifact
      with:
        name: cargo-green
        path: /home/runner/.cargo/bin/cargo-green
        if-no-files-found: error

# \$(login_to_readonly_hub)
#     - run: cargo green supergreen sync
#     - uses: $action__setup_rust_toolchain
#       with:
#         toolchain: $fixed
#         cache-on-failure: true
#     - run: cargo green supergreen sync
#     - run: cargo green supergreen builder rm || true
#     - run: sudo du -sh \$(cargo green supergreen sync data 2>/dev/null) || true
#     - run: sudo cp -r \$(cargo green supergreen sync data 2>/dev/null) /home/runner/builder-cache || true
#     - run: sudo chown -R \$(id -u):\$(id -g) /home/runner/builder-cache
#     - run: du -sh /home/runner/builder-cache || true
#     - run: ls -lha /home/runner/builder-cache/ || true
#     - uses: $action__upload_artifact
#       with:
#         name: builder-data
#         path: /home/runner/builder-cache
#         if-no-files-found: error
EOF
}


restore_builder_data() {
    [[ $# -eq 0 ]]
    cat <<EOF
  # - if: \${{ false }} # TODO: just-sync'd builder cache ends up >500MB (above artifacts free tier)
  #   name: Retrieve saved builder data
  #   uses: $action__download_artifact
  #   with:
  #     name: builder-data
  #     path: /home/runner/builder-cache
  # - if: \${{ false }} # TODO: just-sync'd builder cache ends up >500MB (above artifacts free tier)
  #   run: |
  #     set -x
  #     sudo mkdir -p \$(cargo green supergreen sync data 2>/dev/null)
  #     sudo mv -v /home/runner/builder-cache/* \$(cargo green supergreen sync data 2>/dev/null)/
  #     sudo chown -R root:root \$(cargo green supergreen sync data 2>/dev/null)

EOF
}


cargo_green_setup() {
    [[ $# -eq 0 ]]
    cat <<EOF
    - name: Setup
      run: |
        if ! cargo green supergreen setup; then
            { cargo green supergreen setup 2>/dev/null || true; } | sudo /bin/sh -xe
        fi
EOF
}
