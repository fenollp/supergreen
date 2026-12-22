#!/usr/bin/env -S bash -eu
set -o pipefail

# Usage:                  $0 <name@version>  #=> cargo install one of ./hack/binaries.sh twice with experiment norewrite: without then with a runner, then compare
# Usage:          build=0 $0 ..              #=> Use the cargo-green found on $PATH
# Usage:    runner=podman $0 ..              #=> The runner to compare with $CARGOGREEN_RUNNER=none (default: docker)
# Usage:     diffoscope=0 $0 ..              #=> Compare with diff -r rather than diffoscope (from $PATH, else built as an image)
# Usage:    CARGO=1.100.0 $0 ..              #=> The toolchain to build with, as in ./hack/clis.sh (default: the binary's in ./hack/binaries.sh, else $fixed of ./hack/ck.sh)
#
# The argument picks the first of ./hack/binaries.sh that contains it, as ./hack/clis.sh does,
# with its install args, toolchain and env.
#
# With experiment norewrite, builds see the host's paths. So a crate built with a runner should be
# the same, bit for bit, as when built without one (by the host's rustc): on this machine, with its
# toolchain. Neither reuses nor stores results.
#
# Both get built in the same target dir, as its path ends up in what gets built, then moved under
# one root: $work/none/ and $work/<runner>/, each with its target/ and root/ (where binaries get
# installed). Runners leave a few files of theirs in target dirs: these get set back as cargo has
# them. Then the two trees get compared, whole: the script fails if they differ.
#
# Linked files (proc-macro .so, executables) may differ when the host's linker (cc) isn't the base
# image's.

repo_root=$(realpath "$(dirname "$(dirname "$0")")")
source "$repo_root"/hack/binaries.sh
[[ $# -eq 1 ]] || { sed -n '4,8p' "$0"; exit 1; }
pick_binary "$1"
name_at_version=${nvs[$picked]}
args=${nvs_args[$picked]}
cargo="cargo +${CARGO:-${toolchain[$picked]:-$fixed}}"
runner=${runner:-docker}

if [[ "${build:-1}" = 1 ]]; then
	use_fresh_green_root
	install_green
fi

work=/tmp/cargo-green--hack-norewrite-$(slugify "$name_at_version")
rm -rf "$work" >/dev/null
mkdir -p "$work"
echo "Comparing $name_at_version under $work"

mapfile -t envvars < <(bin_envs "$name_at_version")
experiments=norewrite
for kv in "${envvars[@]}"; do
	case "$kv" in CARGOGREEN_EXPERIMENT=?*) experiments+=,${kv#*=} ;; esac
done
export CARGOGREEN_EXPERIMENT=$experiments
export CARGO_TARGET_DIR=$work/target    # The same path for both builds
export XDG_CACHE_HOME=$work/cache       # No results from elsewhere
export CARGOGREEN_LOG=trace

build() { # <runner>
	local name=$1; shift
	[[ $# -eq 0 ]]
	echo ">>> $name"
	rm -rf "$CARGO_TARGET_DIR"
	# shellcheck disable=SC2086
	if ! env "${envvars[@]}" CARGOGREEN_EXPERIMENT="$CARGOGREEN_EXPERIMENT" CARGOGREEN_RUNNER="$name" CARGOGREEN_LOG_PATH="$work/$name.log" \
		$cargo green install --locked --force --root="$work/$name/root" "$(as_install "$name_at_version")" $args >"$work/$name.out" 2>&1; then
		tail -n30 "$work/$name.out"
		echo "Failed building with runner $name: see $work/$name.out and $work/$name.log"
		exit 1
	fi
	mv "$CARGO_TARGET_DIR" "$work/$name/target"
}

build none
build "$runner"

lhs=$work/none
rhs=$work/$runner

# Runners run build scripts through a shim: in place of the real one, which they rename _<name>.
# Cargo hard links build-script-build to it.
while IFS= read -r -d '' real; do
	dir=${real%/*}
	exe=$dir/${real##*/_}
	links=()
	while IFS= read -r -d '' link; do
		[[ "$link" = "$exe" ]] || links+=("$link")
	done < <(find "$dir" -maxdepth 1 -samefile "$exe" -print0)
	mv "$real" "$exe"
	for link in "${links[@]}"; do ln -f "$exe" "$link"; done
done < <(find "$rhs"/target -path '*/build/*' -name '_build_script_*' -print0)
# Our Containerfiles and Mds
find "$rhs"/target -maxdepth 2 -type f \( -name '*.Dockerfile' -o -regextype posix-extended -regex '.*/[0-9a-f]{16}\.toml' \) -delete

# Cargo writes its cache of rustc's info from a HashMap: in any order
for side in "$lhs" "$rhs"; do
	info=$side/target/.rustc_info.json
	[[ -f "$info" ]] || continue
	jq -cS . "$info" >"$info".sorted
	mv "$info".sorted "$info"
done

echo ">>> comparing $lhs and $rhs"
if command -v diffoscope >/dev/null; then
	diffoscope --exclude-directory-metadata=recursive "$lhs" "$rhs"
elif [[ "${diffoscope:-1}" = 1 ]]; then
	# Some 200MB, rather than the 7GB of registry.salsa.debian.org/reproducible-builds/diffoscope
	# (which compares many more file formats). binutils for ELF files.
	image=$("$runner" build --quiet - <<'EOF'
FROM docker.io/library/debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends binutils diffoscope-minimal xxd && rm -rf /var/lib/apt/lists/*
ENTRYPOINT ["diffoscope"]
EOF
)
	"$runner" run --rm --volume "$work:$work:ro" "$image" --exclude-directory-metadata=recursive "$lhs" "$rhs"
else
	diff -r "$lhs" "$rhs"
fi
echo "Same bits: $(find "$lhs" -type f | wc -l) files"
