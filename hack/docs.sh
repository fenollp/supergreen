#!/usr/bin/env -S bash -eu
set -o pipefail
# set -x

declare -A sections=()
sections['configuration']=1
sections['crate version expressions']=1
sections['security']=1
sections['usage']=1
sections['working offline']=1

envs='CARGOGREEN' # Explicitly undocumented

within=0
title=''
dox=''
while IFS= read -r line; do
	if [[ "${line:0:5}" = '#### ' ]] && [[ "$title" != '' ]]; then
		# A subsection: part of its section's docs
		echo "  $line"
		printf '%s\n' "$line" >>"$dox"
		continue
	fi
	if [[ "${line:0:2}" = '##' ]] && [[ "$within" = 0 ]]; then
		within=1
		title=${line#*'# '}
		# shellcheck disable=SC2199,SC2076
		if [[ "${title:0:2}" = '`$' ]]; then
			# The env settings
			title=${title#*$} && title=${title%*\`} && title=${title/'<expr>'/expr} # CARGOGREEN_PKG_<expr> is a prefix
			envs="$envs $title"
		elif [[ " ${!sections[@]} " =~ " ${title,,} " ]]; then
			# The sections
			title=${title,,}
			(( sections["$title"]++ ))
		else
			within=0 && title='' && continue
		fi
		dox=./cargo-green/docs/${title// /-}.md
		echo "╭─ $dox"
		printf -- '' >"$dox"
		continue
	fi
	[[ "${line:0:2}" != '##' ]] && [[ "$within" != 0 ]] && within=0 && continue
	[[ "$line" = '---' ]] && within=0 && title='' && continue
	[[ "$title" == '' ]] && continue

	echo "  $line"
	printf '%s\n' "$line" >>"$dox"

done <README.md

for section in "${!sections[@]}"; do
	if [[ "${sections["$section"]}" = 2 ]]; then continue; fi
	echo "Wrong section '$section' (${sections["$section"]})!" && exit 1
done

for dox in ./cargo-green/docs/*.md; do
	section=$(basename "$dox" .md)
	section=${section//-/ }
	# shellcheck disable=SC2199,SC2076
	if [[ " ${!sections[@]} " =~ " $section " ]]; then continue; fi
	if [[ " $envs " =~ " $section " ]]; then continue; fi
	echo "Unused $dox!" && exit 1
done

for env in $envs; do
	if [[ "$env" = 'CARGOGREEN' ]]; then continue; fi
	dox="./cargo-green/docs/$env.md"
	if ! grep -F "${env%expr}" "$dox" >/dev/null 2>&1; then
		echo "Weird docs for $env:"
		cat "$dox"
		exit 1
	fi
done

ordered_envs() {
	[[ $# -eq 0 ]]
	# Calls split over lines too (rustfmt's), comments left out
	grep -Ev '^ *//' cargo-green/src/supergreen.rs | tr '\n' ' ' | grep -Eo ' var!\( *[A-Z][A-Z0-9_]*' | sed 's%.*( *%%'
}

echo "Compared with what's coded in supergreen.rs:"
diff -y \
	<(echo "${envs:11}" | sed 's% %\n%g' | sed 's%expr$%%') \
	<(ordered_envs)
echo

echo "Compared with what's in all_our_envs.rs:"
diff -y \
	<(grep -Eo 'CARGOGREEN_[A-Z0-9_]+!\(\)' cargo-green/src/all_our_envs.rs | cut -d! -f1 | sed 's%(%%') \
	<(ordered_envs | grep -v BUILDX_BUILDER)
echo

echo "Compared with what's documented in README.md:"
diff -y \
	<(grep -E '^  - \[`\$' README.md | cut -d '`' -f2 | cut -d '$' -f2 | sed 's%<expr>$%%') \
	<(ordered_envs)
echo
