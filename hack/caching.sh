#!/usr/bin/env -S bash -eu
set -o pipefail
# Checks fail silently (eg. `[[ $a = $b ]]`): say which one, all the way up to the part that ran it
set -o errtrace
trap 'echo "FAILED: line $LINENO: $BASH_COMMAND" >&2' ERR

# Usage:        $0           #=> baseline build, then all other parts, concurrently
# Usage:        $0 <part>..  #=> baseline build, then only these parts
# Usage: jobs=N $0 ..        #=> at most N parts at once (default: 3. Builds here are disk-bound)
#
# Parts: rebuild registry0 registry1 standalone rustc targetdir
#
# Each part has a builder, target dir, results dir, install root and log of its own, and compares
# what it builds to the baseline's (recipe, results and binary): parts never wait on each other.
# The rustc part's recipe ends up staged as recipes/$install_package.Dockerfile, for CI to diff.

repo_root=$(realpath "$(dirname "$(dirname "$0")")")
source "$repo_root"/hack/ck.sh
use_fresh_green_root
install_green

all_parts=(rebuild registry0 registry1 standalone rustc targetdir)
parts=("$@")
[[ ${#parts[@]} -ne 0 ]] || parts=("${all_parts[@]}")
for part in "${parts[@]}"; do
	[[ " ${all_parts[*]} " = *" $part "* ]] || { echo "Unknown part: $part (parts: ${all_parts[*]})"; exit 1; }
done
unset part

install_package=buildxargs@1.4.0
recipe=./recipes/$install_package.Dockerfile

export CARGOGREEN_SYNTAX_IMAGE=docker-image://docker.io/docker/dockerfile:1@sha256:2780b5c3bab67f1f76c781860de469442999ed1a0d7992a5efdf2cffc0e3d769
export CARGOGREEN_BASE_IMAGE=docker-image://docker.io/library/debian:trixie-slim@sha256:cedb1ef40439206b673ee8b33a46a03a0c9fa90bf3732f54704f99cb061d2c5a
export CARGOGREEN_LOG=trace
export CARGOGREEN_EXPERIMENT=rerunsfail # Steps that should be in cache must be
CARGO='cargo +1.85.1'

work=/tmp/cargo-green--hack-caching # One dir per part, plus the baseline's
base=$work/baseline                  # What parts compare to
rm -rf "$work" >/dev/null
mkdir -p "$base"

if [[ ! -L /usr/local/cargo ]]; then
	{ $CARGO green supergreen setup 2>/dev/null || true; } | sudo /bin/sh -xe
fi

# Gives the calling (sub)shell a part of its own: dirs, builder (gone on exit) and recipe path
part_setup() { # <part>
	local name=$1; shift
	[[ $# -eq 0 ]]
	part_dir=$work/$name
	mkdir -p "$part_dir"/{target,cache,root}
	export CARGO_TARGET_DIR=$part_dir/target
	export XDG_CACHE_HOME=$part_dir/cache # Where cargo-green keeps results: fresh, and only ours
	export CARGOGREEN_LOG_PATH=$part_dir/cargo-green.log
	export CARGOGREEN_FINAL_PATH=$part_dir/recipe.Dockerfile
	install_root=$part_dir/root
	results=$XDG_CACHE_HOME/cargo-green/results
	mkdir -p "$results"

	# A builder of our own: this empties its build cache, and reads its data dir
	export BUILDX_BUILDER=supergreen-caching-$name
	docker buildx rm --force --builder "$BUILDX_BUILDER" >/dev/null 2>&1 || true # Left by an interrupted run
	$CARGO green supergreen builder create
	trap 'docker buildx rm --force --builder $BUILDX_BUILDER || true' EXIT
}

part_clean() {
	[[ $# -eq 0 ]]
	rm -rf "${CARGO_TARGET_DIR:?}"/* "$CARGOGREEN_LOG_PATH" "${results:?}"/* "${install_root:?}"/* >/dev/null
}

part_install() { # [cargo install args]..
	$CARGO green install --locked --force "$install_package" --root="$install_root" "$@"
}

compute_installed_bin_sha256() {
	sha256sum "$install_root/bin/${install_package%@*}" | awk '{print $1}'
}

ensure__rewrite_target_dir__works() {
	! grep -F "$CARGO_TARGET_DIR" "$CARGOGREEN_FINAL_PATH"
}

ensure__bin_runs() {
	"$install_root/bin/${install_package%@*}" --help >/dev/null
}

compute_results_shas() { # <entries|whole> => per result: each of its entries' header and contents' sha256 | the sha256 of its tarball and of it (compressed)
	local what=$1; shift
	[[ $# -eq 0 ]]
	local f d
	for f in "$results"/*/*.tar.zst; do
		[[ -f "$f" ]] || continue
		case "$what" in
		entries)
			zstd -dc "$f" | tar -tv --full-time --numeric-owner | sed "s|^|${f##*/} |"
			d=$(mktemp -d)
			zstd -dc "$f" | tar -x -C "$d"
			(cd "$d" && find . -type f -exec sha256sum {} + | sort -k2 | cut -c-16,65-) | sed "s|^|${f##*/} |"
			chmod -R u+w "$d" && rm -rf "$d" ;;
		whole)
			printf '%s tar:%s zst:%s\n' "${f##*/}" \
				"$(zstd -dc "$f" | sha256sum | cut -c-16)" \
				"$(sha256sum <"$f" | cut -c-16)" ;;
		esac
	done
}
ensure__results_same_shas() { # [baseline dir] Results hold md.toml, which holds Containerfile parts: one baseline per $CARGOGREEN_EXPERIMENT
	local baseline=${1:-$base}/results${CARGOGREEN_EXPERIMENT:+.$CARGOGREEN_EXPERIMENT}
	if [[ ! -f $baseline.whole ]]; then
		compute_results_shas entries >"$baseline.entries"
		compute_results_shas whole >"$baseline.whole"
		[[ -s $baseline.whole ]] # ensure some results
	else
		# Entry by entry first: says what differs
		diff --width=150 -y "$baseline.entries" <(compute_results_shas entries)
		diff --width=150 -y "$baseline.whole" <(compute_results_shas whole)
	fi
}

registry_blobs() {
	local dir=$1; shift
	[[ $# -eq 0 ]]
	find "$dir/docker/registry/v2/blobs/sha256/" -type f | while read -r p; do basename "$(dirname "$p")"; done | sort -u
}

echo Sortons nos cartes!
echo


#--- baseline: builds, keeping its recipe, results' shas and binary's sha for the parts to compare to

(
	part_setup baseline
	part_install
	ensure__results_same_shas # => just computes shas
	ensure__rewrite_target_dir__works
	ensure__bin_runs
	compute_installed_bin_sha256 >"$base/bin.sha256"
	cp "$CARGOGREEN_FINAL_PATH" "$base/recipe.Dockerfile"
	grep -A2 '# Pipe this file to:' "$CARGOGREEN_FINAL_PATH"
) >"$work/baseline.log" 2>&1 || { tail -n50 "$work/baseline.log"; echo "baseline: FAILED (log: $work/baseline.log)"; exit 1; }
install_sha=$(cat "$base/bin.sha256")
echo Builds fine
echo


#--- rebuild: offline, from nothing again => same results, same recipe, same binary

part_rebuild() {
	part_setup rebuild
	part_install --frozen --offline
	ensure__results_same_shas # rebuild => same shas
	ensure__rewrite_target_dir__works
	ensure__bin_runs
	[[ $install_sha = $(compute_installed_bin_sha256) ]] # rebuild => no change
	diff -u "$base/recipe.Dockerfile" "$CARGOGREEN_FINAL_PATH"
	echo Re-builds fine
}


#--- registry0, registry1: BuildKit build cache (exported to registries, and as found in the builder's data dir): is it bit-reproducible?

# Results (above) are: the tar exporter rewrites timestamps to $SOURCE_DATE_EPOCH.
# The build cache isn't by default: cache keys are made of contents, not mtimes, so it needn't be.
# With the bitrepro experiment, our RUNs timestamp what they write. What's left then is BuildKit's:
# * the cache config: records' createdAt, and the order of records with the same digest
# * dirs that WORKDIR and ADD --unpack create (parents of WORKDIR's, all of ADD's)
# Once BuildKit has them all bit-reproducible (with bitrepro), this script exits with 42: then make these warnings errors.
# Layers are also compared alone, leaving out image manifests and cache configs.

registry_proxy=mirror.gcr.io # dockerhub gets annoying
start_registry() { # <port> => a fresh registry, serving localhost:<port>
	local port=$1; shift
	[[ $# -eq 0 ]]
	local dir; dir=$(mktemp -d)
	docker rm -f "regis3-$port" >/dev/null 2>&1 || true
	# For $dir's files to be ours. Rootless, the container's root already is: another user couldn't write there
	local user=(--user "$(id -u):$(id -g)")
	if [[ $(docker info -f '{{.SecurityOptions}}') = *name=rootless* ]]; then user=(); fi
	docker run --rm -d --name "regis3-$port" ${user[@]+"${user[@]}"} -p "$port:5000" -v "$dir:/var/lib/registry" "$registry_proxy/registry:3" >/dev/null
	echo "regis3-$port" >>"$part_dir/registries" # Started: for stop_registries
	echo "$dir"
}
stop_registries() { # Those of this part that started, saying which died meanwhile (being --rm, they're gone)
	[[ $# -eq 0 ]]
	local name
	[[ -f "$part_dir/registries" ]] || return 0
	while read -r name; do
		if docker container inspect "$name" >/dev/null 2>&1; then
			docker stop --timeout 2 "$name" >/dev/null || true
		else
			echo "Registry $name died" >&2
		fi
	done <"$part_dir/registries"
}
registry_layers() { # <registry dir> => digests of the layers its manifests list: neither those manifests nor cache configs
	local dir=$1; shift
	[[ $# -eq 0 ]]
	find "$dir/docker/registry/v2/blobs/sha256/" -type f -name data | while read -r p; do
		[[ $(head -c1 "$p") != '{' ]] || jq -r 'select(.schemaVersion == 2) | .layers[]?.digest' "$p"
	done | sort -u
}
warn_unless_same() { # <what> <file> <file> => a row of the summary, into $part_dir/rows
	local what=$1 a=$2 b=$3; shift 3
	[[ $# -eq 0 ]]
	local same differ verdict=differ
	same=$(comm -12 <(sort "$a") <(sort "$b") | wc -l)
	differ=$(comm -23 <(sort "$a") <(sort "$b") | wc -l)
	if [[ -s "$a" ]] && diff -q "$a" "$b" >/dev/null; then
		echo "OK: $what (bitrepro=$bitrepro)"
		verdict=identical
	else
		echo "WARNING: $what (bitrepro=$bitrepro): differ (or are empty)"
		diff --width=150 -y "$a" "$b" | head -n 20 || true
	fi
	printf '%-70s %8s %6s same %6s differ  %s\n' "$what" "$bitrepro" "$same" "$differ" "$verdict" >>"$part_dir/rows"
}
builder_snapshots() { # => mtime and sha256 of every file in the builder's snapshots (minus their ids and paths)
	local data; data=$($CARGO green supergreen sync-data)
	if [[ -z "$data" ]]; then echo "WARNING: builder has no data dir (not a docker-container driver?)" >&2; return 0; fi
	# Read through a container: no need for sudo
	docker run --rm -v "$data:/data:ro" "$registry_proxy/library/busybox:1" \
		find /data/runc-overlayfs/snapshots/snapshots -type f -exec sh -c 'for f; do echo "$(stat -c %Y "$f") $(sha256sum <"$f" | cut -d" " -f1)"; done' _ {} + | sort || true
}
build_writing_cache_to() { # <cache image>...
	local to; to=$(IFS=,; echo "$*")
	CARGOGREEN_CACHE_TO_IMAGES=$to $CARGO green supergreen builder recreate --clean # Empty build cache, new builder knows these registries
	part_clean
	# Write only: reading would just copy blobs over
	CARGOGREEN_CACHE_TO_IMAGES=$to part_install --frozen --offline
	# With bitrepro, results differ from the baseline's: this part's first build is theirs
	if [[ $bitrepro = 1 ]]; then ensure__results_same_shas "$part_dir"; else ensure__results_same_shas; fi
	ensure__rewrite_target_dir__works
	ensure__bin_runs
	[[ $install_sha = $(compute_installed_bin_sha256) ]] # rebuild => no change
}

part_registry() { # <bitrepro: 0|1> Without, or with, the bitrepro experiment
	bitrepro=$1; shift
	[[ $# -eq 0 ]]
	part_setup "registry$bitrepro"
	[[ $bitrepro = 0 ]] || CARGOGREEN_EXPERIMENT+=,bitrepro
	local log=$part_dir/cmp ports=($((12345 + bitrepro)) $((23456 + bitrepro)) $((34567 + bitrepro)))
	trap 'stop_registries; docker buildx rm --force --builder $BUILDX_BUILDER || true' EXIT

	# 1. One build, writing its cache to two registries at once: same blobs?
	local reg1 reg2 reg3
	reg1=$(start_registry "${ports[0]}")
	reg2=$(start_registry "${ports[1]}")
	build_writing_cache_to "docker-image://localhost:${ports[0]}/ca/ching" "docker-image://localhost:${ports[1]}/ca/ching"
	registry_blobs "$reg1" >"$log.reg1"
	registry_blobs "$reg2" >"$log.reg2"
	warn_unless_same 'one build, written to two registries: blobs' "$log.reg1" "$log.reg2"
	builder_snapshots >"$log.snapshots1"

	# 2. The same build, from an empty build cache again: same blobs?
	reg3=$(start_registry "${ports[2]}")
	build_writing_cache_to "docker-image://localhost:${ports[2]}/ca/ching"
	registry_blobs "$reg3" >"$log.reg3"
	warn_unless_same 'two builds, from an empty build cache each: blobs' "$log.reg1" "$log.reg3"
	builder_snapshots >"$log.snapshots2"
	warn_unless_same "two builds, from an empty build cache each: builder's snapshots" "$log.snapshots1" "$log.snapshots2"

	# 3. Of those registries, the layers alone: same ones?
	local n reg
	for n in 1 2 3; do reg=reg$n; registry_layers "${!reg}" >"$log.layers$n"; done
	warn_unless_same 'one build, written to two registries: layers' "$log.layers1" "$log.layers2"
	warn_unless_same 'two builds, from an empty build cache each: layers' "$log.layers1" "$log.layers3"

	rm -rf "$reg1" "$reg2" "$reg3" >/dev/null
	echo Re-builds fine, writing build cache to registries
}
part_registry0() { part_registry 0; }
part_registry1() { part_registry 1; }


#--- standalone: the baseline's recipe builds alone, into the same binary

part_standalone() {
	part_setup standalone
	local out=$CARGO_TARGET_DIR/release/deps/
	local invocation
	invocation=$(grep -vE '^## ' "$base/recipe.Dockerfile" | grep -E '^# ' | tail -n1 | cut -c2- | head -n1 | cut -d'<' -f1 | sed "s%--output=.%-o=$out%")
	$invocation --call=format=json,check   <"$base/recipe.Dockerfile" | jq 'del(.sources[0])'
	$invocation --call=format=json,outline <"$base/recipe.Dockerfile" | jq 'del(.sources[0])'
	$invocation --call=format=json,targets <"$base/recipe.Dockerfile" | jq 'del(.sources[0])'
	$invocation                            <"$base/recipe.Dockerfile"
	"$out/${install_package%@*}" --help >/dev/null
	[[ $install_sha = $(sha256sum "$out/${install_package%@*}" | awk '{print $1}') ]] # rebuild => no change
	echo Builds fine and in a standalone way
}


#--- rustc: another rustc => another base image (at least), other results and another binary

part_rustc() {
	CARGO='cargo +1.85.0'
	part_setup rustc
	part_install --frozen --offline
	diff -u "$base/recipe.Dockerfile" "$CARGOGREEN_FINAL_PATH" || true
	echo 'Change rustc => changes base image (at least)'
	cat <<'EOF' | diff -u - <(diff -u "$base/recipe.Dockerfile" "$CARGOGREEN_FINAL_PATH" | head -n15 | tail -n+7)
-FROM scratch AS rust-dist-d7572ac116341a44
+FROM scratch AS rust-dist-4eaeef31f0d73172
 ARG RUSTUP_DIST_SERVER
-ADD --link --unpack --checksum=sha256:7373132c13e394755d15f01bda4374af59b4daef01b12a83cb3df3f3be38e289 $RUSTUP_DIST_SERVER/dist/2025-03-18/cargo-1.85.1-x86_64-unknown-linux-gnu.tar.xz /
-ADD --link --unpack --checksum=sha256:0aaeffba85359503f874315cd08e0ae8490275d14b41470d36d4fa57fd085916 $RUSTUP_DIST_SERVER/dist/2025-03-18/rust-std-1.85.1-x86_64-unknown-linux-gnu.tar.xz /
-ADD --link --unpack --checksum=sha256:92a5c532b9e87912190128704e0d65825912e3b08a6ee9203c4068d6d1df62c4 $RUSTUP_DIST_SERVER/dist/2025-03-18/rustc-1.85.1-x86_64-unknown-linux-gnu.tar.xz /
+ADD --link --unpack --checksum=sha256:0aff33b57b0e0b102d762a2b53042846c1ca346cff4b7bd96b5c03c9e8e51d81 $RUSTUP_DIST_SERVER/dist/2025-02-20/cargo-1.85.0-x86_64-unknown-linux-gnu.tar.xz /
+ADD --link --unpack --checksum=sha256:285e105d25ebdf501341238d4c0594ecdda50ec9078f45095f793a736b1f1ac2 $RUSTUP_DIST_SERVER/dist/2025-02-20/rust-std-1.85.0-x86_64-unknown-linux-gnu.tar.xz /
+ADD --link --unpack --checksum=sha256:7436f13797475082cd87aa65547449e01659d6a810b4cd5f8aedc48bb9f89dfb $RUSTUP_DIST_SERVER/dist/2025-02-20/rustc-1.85.0-x86_64-unknown-linux-gnu.tar.xz /
EOF
	echo 'Change rustc => changes shas'
	if ensure__results_same_shas >/dev/null; then echo 'Same shas with another rustc!'; exit 1; fi # `! cmd` never trips set -e
	ensure__results_same_shas "$part_dir" # (here, we just compute shas)
	ensure__rewrite_target_dir__works
	ensure__bin_runs
	echo 'Change rustc => change final bin' && [[ $install_sha != $(compute_installed_bin_sha256) ]]

	# https://github.com/rust-lang/cargo/issues/10367#issuecomment-1053678306
	# > This is currently intentional behavior. There are situations where RUSTC changes, but we don't want that to trigger a full recompile. If one rustc emits the same version output as another, then cargo assumes they essentially behave the same, even if they are from different paths. I'm not sure this is something that can be changed without causing unwanted recompiles in some situations.
	#=> no changes to final path (except for that base image)
	echo Changing rustc may change crates metadata
}

# Adding -vv => s/'--cap-lints' 'allow'/'--cap-lints' 'warn'/g
# TODO: cargo -vv test != cargo test: => the rustc flags will change => Dockerfile needs new cache key
# => otherwise docker builder cache won't have the correct hit
# https://rustc-dev-guide.rust-lang.org/backend/libs-and-metadata.html
#=> a filename suffix with content hash?

# Adding +nightly => changes '-C' 'metadata=' and '-C' 'extra-filename='
# Changing CARGOGREEN_LOG_LEVEL shouldn't evict cache


#--- targetdir: every part builds in a target dir of its own, but this one checks it changes nothing else

part_targetdir() {
	part_setup targetdir
	part_install --frozen --offline
	echo 'Change CARGO_TARGET_DIR => no diff!'
	diff -u "$base/recipe.Dockerfile" "$CARGOGREEN_FINAL_PATH"
	ensure__results_same_shas # change targetdir => same results
	ensure__rewrite_target_dir__works
	ensure__bin_runs
	[[ $install_sha = $(compute_installed_bin_sha256) ]] # change targetdir => no binary changes
	echo Changing CARGO_TARGET_DIR only changes runner call!
}


#--- run the parts: concurrently, each logging into $work/<part>.log

max_jobs=${jobs:-3}
declare -A running=() # pid => part
failed=()
reap() { # Waits for one part to end
	local pid
	if wait -n -p pid "${!running[@]}"; then
		echo "${running[$pid]}: ok"
	else
		echo "${running[$pid]}: FAILED (log: $work/${running[$pid]}.log)"
		failed+=("${running[$pid]}")
	fi
	unset "running[$pid]"
}
for part in "${parts[@]}"; do
	while [[ ${#running[@]} -ge $max_jobs ]]; do reap; done
	( "part_$part" ) >"$work/$part.log" 2>&1 &
	running[$!]=$part
	echo "$part: started"
done
while [[ ${#running[@]} -ne 0 ]]; do reap; done
echo

for part in "${failed[@]}"; do
	echo "=== $part (log: $work/$part.log)"
	tail -n50 "$work/$part.log"
done

if [[ -f $work/rustc/recipe.Dockerfile ]]; then
	cp "$work/rustc/recipe.Dockerfile" "$recipe"
	git add "$recipe"
fi

rows=$(cat "$work"/registry*/rows 2>/dev/null || true)
if [[ -n "$rows" ]]; then
	echo "BuildKit build cache bit-reproducibility:"
	printf '  %-70s %8s\n' 'comparison' 'bitrepro'
	sed 's/^/  /' <<<"$rows"
fi

[[ ${#failed[@]} -eq 0 ]] || exit 1

bitrepro_rows=$(awk 'NF > 5 && $(NF-5) == 1' <<<"$rows" | grep -c . || true)
bitrepro_identical=$(awk 'NF > 5 && $(NF-5) == 1 && $NF == "identical"' <<<"$rows" | grep -c . || true)
if [[ $bitrepro_rows -gt 0 ]] && [[ $bitrepro_identical -eq $bitrepro_rows ]]; then
	echo "All identical with bitrepro: BuildKit's build cache is bit-reproducible!"
	exit 42
fi
