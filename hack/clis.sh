#!/usr/bin/env -S bash -eu
set -o pipefail

repo_root=$(realpath "$(dirname "$(dirname "$0")")")
source "$repo_root"/hack/ck.sh
source "$repo_root"/hack/binaries.sh

# Usage:           $0                              #=> generate .github/workflows/clis.yml
#
# Usage:           $0 ( <name@version> | <name> )  #=> cargo install name@version
# Usage:           $0   ok                         #=> cargo install all working bins (not the redundant ones)
#
# Usage:           $0 ( build | package | test )   #=> cargo $cmd ./cargo-green
#
# Usage:    jobs=1 $0 ..                           #=> cargo --jobs=$jobs
# Usage: offline=1 $0 ..                           #=> cargo --frozen (defaults to just: --locked)
# Usage:    rmrf=0 $0 ..                           #=> Don't rm -rf $CARGO_TARGET_DIR/* before cargo ...
# Usage:   reset=1 $0 ..                           #=> cargo green supergreen builder rm --clean; cargo ...
# Usage:   clean=1 $0 ..                           #=> Both reset=1 + rmrf=1
# Usage:   final=0 $0 ..                           #=> Don't generate final Containerfile
# Usage:   build=0 $0 ..                           #=> Use the cargo-green found on $PATH
# Usage: release=0 $0 ..                           #=> Install cargo-green with --debug (quicker to build, slower to run)
# Usage:     cov=1 $0 ..                           #=> Aggregate coverage (from an instrumented cargo-green, see ./hack/cov.sh)
# Usage:       x=1 $0 ..                           #=> set -x
# Usage:  tmpdir=.. $0 <name> ..                   #=> Where target dirs, logs and bin/ go (default: /tmp)
#
# Runs may overlap (reset=1 aside): each installs its own cargo-green into a fresh temp dir.
#
# Usage:          CARGO=.. $0 ..                   #   CARGO='nightly' $0 ..
# Usage:    DOCKER_HOST=.. $0 ..                   #=> Overrides machine
# Usage: BUILDX_BUILDER=.. $0 ..                   #=> Overrides builder (set to "empty" to set BUILDX_BUILDER='')

# TODO: test other runtimes: runc crun containerd buildkit-rootless lima colima
# * CARGOGREEN_BUILDER_IMAGE="docker-image://docker.io/moby/buildkit:buildx-stable-1-rootless"
#   * https://github.com/docker/setup-docker-action testing rootless and containerd
# * a matrix of earlier and earlier versions of: buildkit x buildx/docker x cargo/rustc
# * a local + cached DockerHub proxy

as_env() {
  local name_at_version=$1; shift
  [[ $# -eq 0 ]]
  local envvars_bin; mapfile -t envvars_bin < <(bin_envs "$name_at_version")
  envvars+=("${envvars_bin[@]}")

# # zed's proto crate uses prost-build 0.9 which execs its own bundled protoc binary
# # from within its crate sources => mount build scripts' deps' sources.
# export CARGOGREEN_EXPERIMENT=buildscriptsources,finalpathnonprimary
# export CARGOGREEN_FINAL_PATH=recipes/zed@main.Dockerfile

  if [[ -n "${DOCKER_HOST:-}" ]]; then
    echo Using DOCKER_HOST="$DOCKER_HOST"
    envvars+=(DOCKER_HOST="$DOCKER_HOST")
  fi

  if [[ -n "${CARGOGREEN_LOG_PATH:-}" ]]; then
    echo Using CARGOGREEN_LOG_PATH="$CARGOGREEN_LOG_PATH"
    envvars+=(CARGOGREEN_LOG_PATH="$CARGOGREEN_LOG_PATH")
  fi
  if [[ -n "${CARGOGREEN_LOG:-}" ]]; then
    echo Using CARGOGREEN_LOG="$CARGOGREEN_LOG"
    envvars+=(CARGOGREEN_LOG="$CARGOGREEN_LOG")
  elif [[ "${fromcli:-0}" = 0 ]]; then
    envvars+=(CARGOGREEN_LOG=debug)
  fi
  if [[ -n "${CARGOGREEN_LOG_STYLE:-}" ]]; then
    echo Using CARGOGREEN_LOG_STYLE="$CARGOGREEN_LOG_STYLE"
    envvars+=(CARGOGREEN_LOG_STYLE="$CARGOGREEN_LOG_STYLE")
  fi
  if [[ -n "${CARGOGREEN_RUNNER:-}" ]]; then
    echo Using CARGOGREEN_RUNNER="$CARGOGREEN_RUNNER"
    envvars+=(CARGOGREEN_RUNNER="$CARGOGREEN_RUNNER")
  fi
  if [[ -n "${BUILDX_BUILDER:-}" ]]; then
    echo Using BUILDX_BUILDER="$BUILDX_BUILDER"
    envvars+=(BUILDX_BUILDER="$BUILDX_BUILDER")
  fi
  if [[ -n "${CARGOGREEN_BUILDER_IMAGE:-}" ]]; then
    echo Using CARGOGREEN_BUILDER_IMAGE="$CARGOGREEN_BUILDER_IMAGE"
    envvars+=(CARGOGREEN_BUILDER_IMAGE="$CARGOGREEN_BUILDER_IMAGE")
  fi
  if [[ -n "${CARGOGREEN_SYNTAX_IMAGE:-}" ]]; then
    echo Using CARGOGREEN_SYNTAX_IMAGE="$CARGOGREEN_SYNTAX_IMAGE"
    envvars+=(CARGOGREEN_SYNTAX_IMAGE="$CARGOGREEN_SYNTAX_IMAGE")
  fi
  if [[ -n "${CARGOGREEN_REGISTRY_MIRRORS:-}" ]]; then
    echo Using CARGOGREEN_REGISTRY_MIRRORS="$CARGOGREEN_REGISTRY_MIRRORS"
    envvars+=(CARGOGREEN_REGISTRY_MIRRORS="$CARGOGREEN_REGISTRY_MIRRORS")
  fi
  if [[ -n "${CARGOGREEN_CACHE_IMAGES:-}" ]]; then
    echo Using CARGOGREEN_CACHE_IMAGES="$CARGOGREEN_CACHE_IMAGES"
    envvars+=(CARGOGREEN_CACHE_IMAGES="$CARGOGREEN_CACHE_IMAGES")
  fi
  if [[ -n "${CARGOGREEN_CACHE_FROM_IMAGES:-}" ]]; then
    echo Using CARGOGREEN_CACHE_FROM_IMAGES="$CARGOGREEN_CACHE_FROM_IMAGES"
    envvars+=(CARGOGREEN_CACHE_FROM_IMAGES="$CARGOGREEN_CACHE_FROM_IMAGES")
  fi
  if [[ -n "${CARGOGREEN_CACHE_TO_IMAGES:-}" ]]; then
    echo Using CARGOGREEN_CACHE_TO_IMAGES="$CARGOGREEN_CACHE_TO_IMAGES"
    envvars+=(CARGOGREEN_CACHE_TO_IMAGES="$CARGOGREEN_CACHE_TO_IMAGES")
  fi
  if [[ -n "${CARGOGREEN_FINAL_PATH:-}" ]]; then
    echo Using CARGOGREEN_FINAL_PATH="$CARGOGREEN_FINAL_PATH"
    envvars+=(CARGOGREEN_FINAL_PATH="$CARGOGREEN_FINAL_PATH")
  fi
  if [[ -n "${CARGOGREEN_BASE_IMAGE:-}" ]]; then
    echo Using CARGOGREEN_BASE_IMAGE="$CARGOGREEN_BASE_IMAGE"
    envvars+=(CARGOGREEN_BASE_IMAGE="$CARGOGREEN_BASE_IMAGE")
  fi
  if [[ -n "${CARGOGREEN_SET_ENVS:-}" ]]; then
    echo Using CARGOGREEN_SET_ENVS="$CARGOGREEN_SET_ENVS"
    envvars+=(CARGOGREEN_SET_ENVS="$CARGOGREEN_SET_ENVS")
  fi
  for var in "${!CARGOGREEN_PKG_@}"; do
    echo Using "$var"="${!var}"
    envvars+=("$var=${!var}")
  done
  if [[ -n "${CARGOGREEN_COMPONENTS:-}" ]]; then
    echo Using CARGOGREEN_COMPONENTS="$CARGOGREEN_COMPONENTS"
    envvars+=(CARGOGREEN_COMPONENTS="$CARGOGREEN_COMPONENTS")
  fi
  if [[ -n "${CARGOGREEN_ADD_APT:-}" ]]; then
    echo Using CARGOGREEN_ADD_APT="$CARGOGREEN_ADD_APT"
    envvars+=(CARGOGREEN_ADD_APT="$CARGOGREEN_ADD_APT")
  fi
  if [[ -n "${CARGOGREEN_ADD_APK:-}" ]]; then
    echo Using CARGOGREEN_ADD_APK="$CARGOGREEN_ADD_APK"
    envvars+=(CARGOGREEN_ADD_APK="$CARGOGREEN_ADD_APK")
  fi
  if [[ -n "${CARGOGREEN_EXPERIMENT:-}" ]]; then
    echo Using CARGOGREEN_EXPERIMENT="$CARGOGREEN_EXPERIMENT"
    envvars+=(CARGOGREEN_EXPERIMENT="$CARGOGREEN_EXPERIMENT")
  fi
}

# Binary-specific envs are passed to `env` as-is (not via $GITHUB_ENV: that would keep literal quotes
# and GITHUB_* names such as GITHUB_SHA can't be overridden there)
bin_envs_snippet() {
  [[ $# -eq 0 ]]
  printf '%s\n' "mapfile -t envs < <(jq -r '(. // {}) | to_entries[] | \"\\(.key)=\\(.value)\"' <<<'\${{ toJSON(matrix.bin.envs) }}')"
}

# Prints the single workflow running every CI binary (see ./hack/binaries.sh) as a matrix
workflow() {
  [[ $# -eq 0 ]]
  local registry=/tmp/.local-registry
  local registry_new=$registry-new
  local root=/tmp
  local json; json=$("$repo_root"/hack/binaries.sh json)
  local bins; bins=$(jq -c '.[]' <<<"$json" | sed 's/^/        - /')

  # binaries.sh only lists what is not a default and what can't be computed from nv:
  local cargo_x="\${{ matrix.bin.cargo || 'cargo' }}"
  local args_x="\${{ matrix.bin.args }}"
  # GitHub expressions have no string replace function: these come from the "Names" step
  local install_x="\$INSTALL"
  # Runners other than the default one: they write no recipe (see the "Names" step)
  local runners=(nix bwrap buildkit podman)
  local buildkit="matrix.runner == 'docker'"

  cat <<EOF
on:
  push:
  # Lets closing then reopening a PR start CI: pushes made with GITHUB_TOKEN (e.g. the audit-fix PR) trigger no push event.
  pull_request:
    types: [reopened]
name: CLIs
permissions: {}
jobs:


$(bin_job)

$(jobdef cli)
    name: \${{ matrix.bin.nv }} \${{ matrix.toolchain }} \${{ matrix.runner }}
    continue-on-error: \${{ matrix.toolchain != '$stable' }}
    strategy:
      fail-fast: false
      matrix:
        # GitHub has no job priorities, but creates (so queues) jobs in the order of this matrix's keys
        # (the first one varying slowest), then of their values: all docker jobs go first
        runner:
        - docker
$(printf '        - %s\n' "${runners[@]}")
        toolchain:
        - $stable
        - $fixed
        exclude:
        - toolchain: \${{ github.ref != 'refs/heads/main' && '$stable' }}
        # Generated by ./hack/binaries.sh json
        bin:
$bins
    env:
    # CARGOGREEN_CACHE_FROM_IMAGES: docker-image://localhost:12345/\${{ github.repository }}
    # CARGOGREEN_CACHE_TO_IMAGES: docker-image://localhost:23456/\${{ github.repository }}
      CARGOGREEN_EXPERIMENT: finalpathnonprimary,rerunsfail # dumps on each build call, and fails when cached steps run again
      CARGOGREEN_LOG: debug
      CARGOGREEN_LOG_PATH: logs.txt
      CARGOGREEN_RUNNER: \${{ matrix.runner }}
    needs: bin
    steps:
    - uses: $action__checkout
      with:
        persist-credentials: false
    - name: Names
      # Same as as_install and slugify (hack/binaries.sh)
      run: |
        nv='\${{ matrix.bin.nv }}'
        install=\${nv%@main}
        install=\${install%@master}
        slug=\$(sed 's%@%_%g;s%+%_%g;s%\\.%-%g;s%/%%g;s%:%%g' <<<"\$nv")
        echo "INSTALL=\$install" >>"\$GITHUB_ENV"
        echo "CARGO_TARGET_DIR=/tmp/clis-\$slug" >>"\$GITHUB_ENV"
        # Recipes are BuildKit's: only the default runner writes (and checks) them
        if [[ '\${{ matrix.runner }}' = docker ]]; then
          echo "CARGOGREEN_FINAL_PATH=recipes/\$nv.Dockerfile" >>"\$GITHUB_ENV"
        fi
    - name: Cache the Rust toolchain
      uses: ./.github/actions/cache
      with:
        path: |
          ~/.rustup/toolchains/
          ~/.rustup/update-hashes/
        key: \${{ github.job }}-\${{ runner.os }}-rustup-\${{ matrix.toolchain }}
    - name: Install the Rust toolchain
      # Not actions-rust-lang/setup-rust-toolchain: it would only add caching of target/ (cargo-green's job) and annotations
      run: |
        rustup toolchain install \${{ matrix.toolchain }} --profile minimal --no-self-update
        rustup default \${{ matrix.toolchain }}


$(restore_bin)
$(restore_builder_data)
$(login_to_readonly_hub)

    - name: Cache \`cargo fetch\` (per CLI)
      uses: ./.github/actions/cache
      with:
        path: |
          ~/.cargo/registry/index/
          ~/.cargo/registry/cache/
          ~/.cargo/git/db/
        key: \${{ github.job }}-\${{ runner.os }}-cargo-deps-\${{ matrix.bin.sha1 }}

    - name: Prepare local private registry cache
      if: \${{ env.CARGOGREEN_CACHE_FROM_IMAGES != '' || env.CARGOGREEN_CACHE_TO_IMAGES != '' }}
      run: |
        # https://github.com/fenollp/supergreen/actions/caches
        mkdir -p $registry
        mkdir -p $registry_new
    - name: 🔵 Restore local private registry cache
      if: \${{ env.CARGOGREEN_CACHE_FROM_IMAGES != '' || env.CARGOGREEN_CACHE_TO_IMAGES != '' }}
      uses: ./.github/actions/cache-restore
      with:
        path: $registry
        # github.run_id: https://github.com/actions/toolkit/issues/658#issuecomment-2640690759
        key: localprivatereg-\${{ runner.os }}-\${{ matrix.toolchain }}-\${{ matrix.bin.nv }}-\${{ github.run_id }}
        restore-keys: |
          localprivatereg-\${{ runner.os }}-\${{ matrix.toolchain }}-\${{ matrix.bin.nv }}-
          localprivatereg-\${{ runner.os }}-\${{ matrix.toolchain }}-
          localprivatereg-\${{ runner.os }}-
          localprivatereg-

    - name: Pull regist3 image
      if: \${{ env.CARGOGREEN_CACHE_FROM_IMAGES != '' || env.CARGOGREEN_CACHE_TO_IMAGES != '' }}
      run: |
        false \\
        || docker build --tag regist3 - <<<'FROM docker.io/registry:3' \\
        || docker build --tag regist3 - <<<'FROM mirror.gcr.io/registry:3' \\
        || docker build --tag regist3 - <<<'FROM public.ecr.aws/docker/registry:3' \\
        || exit 1
    - name: Start "cache from" image registry
      if: \${{ env.CARGOGREEN_CACHE_FROM_IMAGES != '' }}
      run: docker run --name=reg-from --rm --detach -p 12345:5000 --user \$(id -u):\$(id -g) -v     $registry:/var/lib/registry regist3
    - name: Start "cache to" image registry
      if: \${{ env.CARGOGREEN_CACHE_TO_IMAGES != '' }}
      run: docker run --name=reg-to   --rm --detach -p 23456:5000 --user \$(id -u):\$(id -g) -v $registry_new:/var/lib/registry regist3

    - name: Start a buildkitd, and put its buildctl on \$PATH
      if: \${{ matrix.runner == 'buildkit' }}
      run: |
        # The managed builder's daemon: its config has Docker Hub's mirrors. Builds then reach it
        # as \$BUILDKIT_HOST, which must be unset while creating it.
        CARGOGREEN_RUNNER=buildkit cargo green supergreen builder create
        mkdir -p ~/.local/bin
        docker cp buildx_buildkit_supergreen0:/usr/bin/buildctl ~/.local/bin/
        echo ~/.local/bin >>"\$GITHUB_PATH"
        echo BUILDKIT_HOST=docker-container://buildx_buildkit_supergreen0 >>"\$GITHUB_ENV"
    - name: Put buildctl on \$PATH (podman's buildkitd is ours to start)
      if: \${{ matrix.runner == 'podman' }}
      run: |
        mkdir -p ~/.local/bin
        podman run --rm --entrypoint=cat docker.io/moby/buildkit:v\$(cat cargo-green/latest_buildkit.txt) /usr/bin/buildctl >~/.local/bin/buildctl
        chmod +x ~/.local/bin/buildctl
        echo ~/.local/bin >>"\$GITHUB_PATH"

$(cargo_green_setup)
    - name: Let unprivileged user namespaces be (bwrap), which Ubuntu's AppArmor restricts
      if: \${{ matrix.runner == 'nix' || matrix.runner == 'bwrap' }}
      run: sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0
    - if: \${{ matrix.runner == 'nix' }}
      uses: $action__install_nix
    - if: \${{ matrix.runner == 'bwrap' }}
      run: sudo apt-get install -y --no-install-recommends bubblewrap
    - if: \${{ matrix.runner != 'docker' }}
      run: cargo green supergreen doctor
    - name: 🔵 Envs
      run: cargo green supergreen env
    - if: \${{ matrix.toolchain != '$stable' }}
      run: cargo green supergreen show-rust-base 2>/dev/null | grep '\${{ matrix.toolchain }}'
    - if: \${{ $buildkit }}
      run: cargo green supergreen builder
    - name: 🔵 Envs again
      run: cargo green supergreen env

$(cache_usage "$buildkit")
    - name: 🔵 $cargo_x green install
      id: do-try
      timeout-minutes: 11
      continue-on-error: true
      run: |
$(unset_action_envs)
        $(bin_envs_snippet)
        env "\${envs[@]}" \\
          $cargo_x green -vv install --locked --force --root=$root $install_x $args_x |& tee _
    - name: 🔵 $cargo_x green install --jobs=1
      id: do-try-jobs1
      timeout-minutes: 11
      if: \${{ steps.do-try.outcome == 'failure' }}
      run: |
$(unset_action_envs)
        $(bin_envs_snippet)
        env "\${envs[@]}" \\
          $cargo_x green -vv install --jobs=1 --locked --force --root=$root $install_x $args_x |& tee _ && printf '' >_
    - if: \${{ always() && matrix.toolchain != '$stable' && env.CARGOGREEN_FINAL_PATH != '' }}
      uses: ./.github/actions/upload-artifact
      name: Upload recipe
      with:
        name: \${{ matrix.bin.nv }}.Dockerfile
        path: \${{ env.CARGOGREEN_FINAL_PATH }}
$(postconds _)
$(cache_usage "$buildkit")
$(disk_usage)
$(set_bins_hashes "$root")

    - name: 🔵 Ensure running the same command twice without modifications...
      run: |
$(unset_action_envs)
        $(bin_envs_snippet)
        env "\${envs[@]}" \\
          $cargo_x green -vv install --locked --force --root=$root $install_x $args_x |& tee _
$(postcond_fresh _)
$(postconds _)
$(check_bins_hashes "$root")

    - name: 🔵 Try CARGOGREEN_RUNNER=none with the same command twice without modifications...
      run: |
$(unset_action_envs)
        $(bin_envs_snippet)
        env "\${envs[@]}" CARGOGREEN_RUNNER=none \\
          $cargo_x green -vv install --locked --force --root=$root $install_x $args_x |& tee _
$(postcond_fresh _)
$(postconds _)
$(check_bins_hashes "$root")

    - run: rm -rf $root/bin/* \$CARGO_TARGET_DIR/* >/dev/null
    - name: 🔵 Reuse locally cached results...
      run: |
$(unset_action_envs)
        $(bin_envs_snippet)
        env "\${envs[@]}" CARGOGREEN_RUNNER=none \\
          $cargo_x green -vv install --locked --force --root=$root $install_x $args_x |& tee _
    - name: ...is blazingly fearlessly lightspeed fast
      run: |
        grep Finished ./_ || exit 1
        grep Finished ./_ | grep -E ....s || exit 1
$(postconds _)
$(check_bins_hashes "$root")
$(check_bins_help "$root")

    - name: 🔵 Compare old/new local private registry image digests
      if: \${{ always() && env.CARGOGREEN_CACHE_FROM_IMAGES != '' && env.CARGOGREEN_CACHE_TO_IMAGES != '' }}
      run: |
        diff --width=150 -y \\
          <(find $registry/docker/registry/v2/blobs/sha256/??/ -type d | awk -F/ '{print \$NF}' | sort -u) \\
          <(find $registry_new/docker/registry/v2/blobs/sha256/??/ -type d | awk -F/ '{print \$NF}' | sort -u) || true
        du -sh $registry $registry_new || true
    - name: Local private registry cache dance
      if: \${{ always() && env.CARGOGREEN_CACHE_FROM_IMAGES != '' && env.CARGOGREEN_CACHE_TO_IMAGES != '' }}
      run: |
        # [ci: caches keep growing](https://github.com/moby/buildkit/issues/1850)
        docker stop --timeout 10 reg-from reg-to
        rm -rf $registry
        mv $registry_new $registry
  # - name: Save local private registry cache
  #   uses: actions/cache/save@v5
  #   if: \${{ false }} # TODO: drop when digests are stable
  #   with:
  #     path: $registry
  #     key: localprivatereg-\${{ runner.os }}-\${{ matrix.toolchain }}-\${{ matrix.bin.nv }}-\${{ github.run_id }}

$(cache_usage "$buildkit")
$(disk_usage)

EOF
}

# No args: generate the CI workflow, a matrix over ./hack/binaries.sh
#   debug webui at https://github.com/fenollp/supergreen/actions/workflows/clis.yml
if [[ $# = 0 ]]; then
  workflow >"$repo_root"/.github/workflows/clis.yml
  slows=() ; redundant=() ; actual=0
  for i in "${!nvs[@]}"; do
    if in_ci "$i"; then ((actual+=1)); continue; fi
    case "${oks[$i]:0:1}" in
      O) slows+=("${nvs[$i]}") ;;
      0) redundant+=("${nvs[$i]}") ;;
    esac
  done
  echo Too slow to use:
  printf '  %s\n' "${slows[@]}" | sort
  echo Redundant in corpus:
  printf '  %s\n' "${redundant[@]}" | sort
  echo Produced: "$actual" / "$((actual + ${#slows[@]} + ${#redundant[@]}))" jobs in 1 workflow
  exit
fi


arg1=$1; shift

rmrf=${rmrf:-1}
reset=${reset:-0}
[[ "${clean:-0}" = 1 ]] && rmrf=1 && reset=1
jobs=${jobs:-''} ; [[ "$jobs" != '' ]] && jobs="--jobs=$jobs"
frozen=--locked ; [[ "${offline:-}" = '1' ]] && frozen=--frozen
final=${final:-1}
build=${build:-1}
release=${release:-1} ; [[ "$release" = 1 ]] && release='' ; [[ "$release" = 0 ]] && release=--debug
cov=${cov:-0}
x=${x:-0} ; [[ "$x" = 1 ]] && x='set -x' ; [[ "$x" = 0 ]] && x=:

envvars=()

orig_PATH=$PATH

# Installs our `cargo-green` (unless build=0), and has envvars lead to it
setup_green() {
  [[ $# -eq 0 ]]
  if [[ "$cov" = 1 ]]; then
    use_fresh_green_root
    "$repo_root"/hack/cov.sh install "$green_root"/bin
    envvars+=("$("$repo_root"/hack/cov.sh env)")
  elif [[ "$build" = 1 ]]; then
    use_fresh_green_root
    install_green $release ${frozen#--locked}
  fi
  local green
  if ! green=$(command -v cargo-green); then
    echo 'There is no cargo-green on $PATH: leave build=1' >&2
    exit 1
  fi
  ls -lha "$green"

  # Ad-hoc $PATH otherwise macOS has troubles with string length
  shortPATH=$(dirname "$green")
  for cmd in cargo docker; do
    shortPATH="$shortPATH:"$(dirname "$(which $cmd)")""
  done
  while read -d: -r path; do
    if ! [[ "$shortPATH" =~ (^"$path":|:"$path":|:"$path"$) ]]; then
      shortPATH="$shortPATH:$path"
    fi
  done <<<"$PATH"
  envvars+=(PATH=$shortPATH)
}


# Special first arg handling..
case "$arg1" in
  # Try all, sequentially
  ok)
    for i in "${!nvs[@]}"; do
      o=${oks[$i]}
      case "${o:0:1}" in
          o|O) ;;
          *) continue ;;
      esac
      name_at_version=${nvs[$i]}
      "$0" "${name_at_version#*@}"
    done
    exit $? ;;

  build | package | test)
    $x
    # Keep target dir within PWD so it emulates a local build somewhat
    # Concurrent runs each get their own: the first free of tmp-$arg1, tmp-$arg1-2, ..
    mkdir -p "$PWD"/target
    tmptrgt=$PWD/target/tmp-$arg1
    n=1
    until mkdir "$tmptrgt".lock 2>/dev/null; do
      [[ -d "$tmptrgt".lock ]] || exit 1 # Failed for another reason
      n=$((n+1)); tmptrgt=$PWD/target/tmp-$arg1-$n
    done
    trap 'rmdir "$tmptrgt".lock; rm -rf "${green_root:-}"' EXIT
    tmplogs=$tmptrgt.logs.txt
    mkdir -p "$tmptrgt"
    if [[ "$rmrf" = '1' ]]; then rm -rf "$tmptrgt"/* || exit 1; fi
    setup_green
    if [[ "$reset" = 1 ]]; then env PATH="$shortPATH" cargo green supergreen builder rm --clean || exit 1; fi
    rm $tmplogs >/dev/null 2>&1 || true
    touch $tmplogs

    # case "$OSTYPE" in
    #   darwin*) osascript -e "$(printf 'tell app "Terminal" \n do script "tail -f %s" \n end tell' $tmplogs)" ;;
    #   *)       xdg-terminal-exec tail -f $tmplogs ;;
    # esac

    cargo=cargo ; [[ "${CARGO:-}" != '' ]] && cargo="cargo +$CARGO"

    envvars+=(CARGO_TARGET_DIR=$tmptrgt)
    envvars+=(CARGOGREEN_EXPERIMENT=finalpathnonprimary)
    envvars+=(CARGOGREEN_FINAL_PATH=$tmptrgt/cargo-green.Dockerfile)
    envvars+=(CARGOGREEN_LOG_PATH=$tmplogs)
    as_env cargo-green

    echo "$arg1"
    echo "Target dir: $tmptrgt"
    echo "Logs: $tmplogs"
    env "${envvars[@]}" $cargo green $arg1 $jobs --all-features $frozen -p cargo-green
    exit ;;

  *)
    pick_binary "$arg1" || exit 1
    name_at_version=${nvs[$picked]}
    args=${nvs_args[$picked]}
    cargo="cargo +${toolchain["$picked"]:-${CARGO:-$fixed}}"
    timings=; [[ '1.61' = "$(printf "%s\n1.61\n" "${cargo/cargo +}" | sort -V | head -n1)" ]] && timings=--timings
    case "${cargo/cargo +}" in nightly-201*|nightly-2020-*|nightly-2021-*) timings= ;; esac
    ;;
esac


slug=$(slugify "$name_at_version") #$(slugify "${DOCKER_HOST:-}")
setup_green
# Concurrent runs each get their own session, target dir and logs: the first free of slug, slug-2, ..
# Always target our own session ("=" is an exact match): untargeted tmux commands hit whichever pane/session
# is current, e.g. the one running this very script when it is itself inside tmux.
session_name=$slug
n=1
until tmux new-session -d -s "$session_name" 2>/dev/null; do
  tmux has-session -t "=$session_name" || exit 1 # Failed for another reason
  n=$((n+1)); session_name=$slug-$n
done
tmpdir=${tmpdir:-/tmp}
mkdir -p "$tmpdir"
tmpdir=$(cd "$tmpdir" && pwd) # Absolute: tmux panes may not share our cwd
tmptrgt=$tmpdir/clis-$session_name
tmplogs=$tmptrgt.logs.txt
tmpbins=$tmpdir

envvars+=(CARGOGREEN_LOG_PATH="$tmplogs")
envvars+=(CARGO_TARGET_DIR="$tmptrgt")
if [[ "$final" = '1' ]]; then
  envvars+=(CARGOGREEN_FINAL_PATH=recipes/$name_at_version.Dockerfile)
  envvars+=(CARGOGREEN_EXPERIMENT=finalpathnonprimary) #,finalpathcomments)
fi



RUNNER_PATCHED=${RUNNER_PATCHED:-0}                    # Use custom BuildKit+buildx
if [[ $RUNNER_PATCHED = 1 ]]; then
  $x
  RUNNER_PATCHED_REBUILD=${RUNNER_PATCHED_REBUILD:-0}  # Force patch_and_build_buildkit & _buildx
  HUBACCOUNT=${HUBACCOUNT:-fenollexai}                 # DockerHub account hosting the patched images
  MSG_SIZE_MULT=${MSG_SIZE_MULT:-8}                    # Multiply the 16 MiB default (8*16 -> 128 MiB)

  BUILDKIT_REF=9037f21f69a23c8839693910d66ef9e502f63c09
  BUILDKIT_REF=${BUILDKIT_REF:-$(cat "$repo_root"/cargo-green/latest_buildkit.txt | sed -E 's/([0-9]+[.][0-9]+).+/v\1/')}
  TAG=patched-$BUILDKIT_REF
  BUILDER=$HUBACCOUNT/moby_buildkit:$TAG
  FRONTEND=$HUBACCOUNT/docker_dockerfile:$TAG

  patch_msgsize() {
    local dir=$1; shift
    [[ $# -eq 0 ]]
    for f in $(grep -rlE 'defaults.DefaultMax(Recv|Send)MsgSize' "$dir"); do
      case "$f" in
#buildx
        # */vendor/github.com/moby/buildkit/client/client.go) ;; # needed
        */vendor/github.com/moby/buildkit/session/grpc.go) continue ;; #not needed

#buildkit
        # */client/client.go) continue ;; # needed
        # */cmd/buildkitd/main.go) continue ;; # needed
        # */cmd/buildkitd/main_oci_worker.go) continue ;; # not needed (weirdly)
        # */frontend/gateway/gateway.go) continue ;; # needed
        # */frontend/gateway/grpcclient/client.go) continue ;; # needed
        */session/grpc.go) continue ;; # not needed
        */vendor/github.com/containerd/containerd/v2/client/client.go) continue ;; # not needed
      esac

      sed -i -E \
        -e "s/\((defaults\.DefaultMaxRecvMsgSize)\)/($MSG_SIZE_MULT * \1)/g" \
        -e "s/\((defaults\.DefaultMaxSendMsgSize)\)/($MSG_SIZE_MULT * \1)/g" \
        "$f"
    done
  }

  patch_and_build_buildkit() {
    local SRC_DIR=$repo_root/target/cargo-green-patched/buildkit-src
    mkdir -p "$SRC_DIR"
    rm -rf "$SRC_DIR"
    git clone --quiet --depth=1 https://github.com/moby/buildkit.git "$SRC_DIR"
    pushd "$SRC_DIR"
    git fetch --quiet --depth=1 origin "$BUILDKIT_REF"
    git checkout --quiet "$BUILDKIT_REF"
    popd
    patch_msgsize "$SRC_DIR"
    docker buildx build "$SRC_DIR" --target buildkit --push --load \
      --tag "$BUILDER"
    docker buildx build "$SRC_DIR" --push --load --file "$SRC_DIR/frontend/dockerfile/cmd/dockerfile-frontend/Dockerfile" \
      --tag "$FRONTEND"
  }

  patch_and_build_buildx() {
    local ref=v0.35.0
    local SRC_DIR=$repo_root/target/cargo-green-patched/buildx-src
    mkdir -p "$SRC_DIR"
    rm -rf "$SRC_DIR"
    git clone --quiet --depth=1 --branch="$ref" https://github.com/docker/buildx "$SRC_DIR"
    patch_msgsize "$SRC_DIR"
    pushd "$SRC_DIR"
    go build -mod=vendor -trimpath \
      -ldflags "-X github.com/docker/buildx/version.Version=patched-$ref -X github.com/docker/buildx/version.Revision=a319e5b15052cf6557ceb666eb8ff6e32380b782 -X github.com/docker/buildx/version.Package=github.com/docker/buildx" \
      -o bin/docker-buildx ./cmd/buildx
    popd
    cp "$SRC_DIR"/bin/docker-buildx ~/.docker/cli-plugins/
    docker buildx version | grep -F "$ref"
  }

  if [[ $RUNNER_PATCHED_REBUILD = 1 ]]; then
    patch_and_build_buildkit
    patch_and_build_buildx
  fi
  builder_image="$(docker inspect -f '{{range .RepoDigests}}{{.}}{{end}}' "$BUILDER")"
  syntax_image="$(docker inspect -f '{{range .RepoDigests}}{{.}}{{end}}' "$FRONTEND")"
  if [[ $RUNNER_PATCHED_REBUILD = 1 ]]; then
    docker buildx rm --builder=superpatched --force || true
    # NOTE: missing many settings with just this command:
    docker buildx create --bootstrap --name=superpatched --driver=docker-container --driver-opt=image="$builder_image"
  fi
  envvars+=(CARGOGREEN_BUILDER_IMAGE=docker-image://$builder_image)
  envvars+=(CARGOGREEN_SYNTAX_IMAGE=docker-image://$syntax_image)
  envvars+=(BUILDX_BUILDER=superpatched)
  set +x
fi



if [[ "$rmrf" = '1' ]]; then
  rm -rf "$tmptrgt"/*
fi

tmux_t="=$session_name:"
tmux select-window -t "=$session_name:0"

send() {
  tmux send-keys -t "$tmux_t" " $* && tmux select-layout -t \"$tmux_t\" even-vertical && exit" C-m
}

rm -f "$tmplogs"; touch "$tmplogs"
send "$x" '&&' "tail -f $tmplogs; :"
tmux select-layout -t "$tmux_t" even-vertical
tmux split-window -t "$tmux_t"

# RUSTFLAGS="--remap-path-prefix=$tmptrgt="

as_env "$name_at_version"
send \
  'if' '[[' "$reset" '=' '1' ']];' 'then' env "$(printf '%q' PATH="$shortPATH")" $cargo green supergreen builder rm --clean '||' 'exit' '1;' 'fi' \
  '&&' "$(printf '%q ' "${envvars[@]}")" $cargo green -vv install $timings $jobs --root=$tmpbins $frozen --force "$(as_install "$name_at_version")" "$args" \
  '&&' tmux kill-session -t "=$session_name"
tmux select-layout -t "$tmux_t" even-vertical

tmux attach-session -t "$tmux_t"
# A session still there (detached from, or failed) may still be using our cargo-green
tmux has-session -t "=$session_name" 2>/dev/null || rm -rf "${green_root:-}"

if [[ "$final" = '1' ]]; then
  cat recipes/$name_at_version.Dockerfile | sed "s%/home/$USER/%/home/runner/%g" >recipes/$name_at_version.Dockerfile-$$
  mv recipes/$name_at_version.Dockerfile-$$ recipes/$name_at_version.Dockerfile
fi

echo "$name_at_version"
echo "Target dir: $tmptrgt"
echo "Logs: $tmplogs"

for arg in "$@"; do
  PATH=$orig_PATH "$0" "$arg" # Only that run's cargo-green is to be on $PATH
done
