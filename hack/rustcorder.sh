#!/usr/bin/env -S bash -eu
set -o pipefail

# Usage:    $0 <toolchain>  #=> Whether that rustc builds other bits when arguments cargo-green sorts come in another order
#
# cargo-green sorts rustc's arguments (see Arg::sort_key), but for those whose order matters.
# This builds a few crates with cargo, then calls rustc again as cargo did, but for one kind
# of argument at a time given in reverse order, and compares the .rmeta files.
# A DIFF for a kind cargo-green sorts (--extern) means its sort is wrong for that rustc: the script
# then fails. Others (--cfg and --check-cfg) only get sorted for rustcs that answer they don't care
# (see the cfgs-in-order challenge, in cargo-green/src/challenges/cfgs_in_order.rs): reported only, a DIFF where
# that challenge answers false would mean it no longer reproduces what these crates do.

[[ $# -eq 1 ]] || { sed -n '4p' "$0"; exit 1; }
tc=$1

work=/tmp/cargo-green--hack-rustcorder-$tc
rm -rf "$work" >/dev/null
mkdir -p "$work"/src
cd "$work"
cat >Cargo.toml <<'EOF'
[package]
name = "rustcorder"
version = "0.1.0"
edition = "2021"

[dependencies]
rustix = { version = "=1.1.2", features = ["fs"] } # --cfgs from its build script, --check-cfgs, --externs
textwrap = "=0.16.2"                               # --check-cfgs that change its .rmeta on 1.85..1.98
EOF
touch src/lib.rs

echo "Building with $(rustc +"$tc" -V)"
cargo +"$tc" build -v >build.log 2>&1 || { tail -n30 build.log; exit 1; }

kinds=(--cfg --check-cfg --extern)
sorted=(--extern)
diffs=0
for krate in rustix textwrap; do
	line=$(grep -E "Running \`.+ --crate-name $krate .+src/lib.rs" build.log)
	line=${line#*Running \`}
	eval "words=(${line%\`})"
	envs=()
	for ((i = 0; i < ${#words[@]}; i++)); do
		[[ "${words[i]}" == *rustc ]] && break
		envs+=("${words[i]}")
	done
	rustc=${words[i]}
	args=("${words[@]:i+1}")

	call() { # <name> <args>...
		local out=$work/out-$krate-$1; shift
		rm -rf "$out" && mkdir "$out"
		local a=("$@") j
		for ((j = 0; j < ${#a[@]}; j++)); do [[ "${a[j]}" = --out-dir ]] && a[j+1]=$out; done
		env "${envs[@]}" "$rustc" "${a[@]}" >/dev/null 2>&1
		find "$out" -name '*.rmeta'
	}

	reversed() { # <kind>: args, with that kind's values in reverse order
		local kind=$1 j k=0 vals=()
		for ((j = 0; j < ${#args[@]}; j++)); do [[ "${args[j]}" = "$kind" ]] && vals+=("${args[j+1]}"); done
		local out=("${args[@]}")
		for ((j = 0; j < ${#out[@]}; j++)); do
			[[ "${out[j]}" = "$kind" ]] || continue
			out[j+1]=${vals[${#vals[@]}-1-k]}
			((k += 1))
		done
		printf '%s\0' "${out[@]}"
	}

	as_is=$(call as-is "${args[@]}")
	for kind in "${kinds[@]}"; do
		n=$(printf '%s\n' "${args[@]}" | grep -cxF -- "$kind" || true)
		if [[ "$n" -lt 2 ]]; then
			printf '%-9s %-12s n/a\n' "$krate" "$kind"
			continue
		fi
		mapfile -d '' -t permuted < <(reversed "$kind")
		other=$(call "${kind#--}" "${permuted[@]}")
		if cmp -s "$as_is" "$other"; then
			printf '%-9s %-12s same (%d)\n' "$krate" "$kind" "$n"
		elif [[ " ${sorted[*]} " == *" $kind "* ]]; then
			printf '%-9s %-12s DIFF (%d)\n' "$krate" "$kind" "$n"
			((diffs += 1))
		else
			printf '%-9s %-12s DIFF (%d), sorted unless rustc cares\n' "$krate" "$kind" "$n"
		fi
	done
done

rm -rf "$work"
[[ "$diffs" -eq 0 ]]
