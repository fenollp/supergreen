#!/usr/bin/env -S bash -eu
set -o pipefail

repo_root=$(realpath "$(dirname "$(dirname "$0")")")

[[ $# -ne 0 ]] && echo "Usage: $0" && exit 1


branch=$(git rev-parse --abbrev-ref HEAD 2>/dev/null)

runID=$(gh run list --branch "$branch"  --json databaseId,workflowName --jq '.[] | select(.workflowName | test("^CLIs$")) | .databaseId' | head -n 1)
gh run download "$runID" --pattern '*.Dockerfile'
for f in *.Dockerfile/*.Dockerfile; do
	echo $f
	mv $f recipes/
	rmdir $(dirname $f)
	f=recipes/$(basename $f)

	# When diffing, ignore changes that mention PKG version and image digests.
	if git --no-pager diff --exit-code \
		-- $f; then
		git checkout -- $f 2>/dev/null || true
	# else
	# 	"$repo_root"/hack/graph.sh $f
	fi
done

hacksID=$(gh run list --branch "$branch" --json databaseId,workflowName --jq '.[] | select(.workflowName | test("^Hacks$")) | .databaseId' | head -n 1)
jobID=$(gh run view "$hacksID" --json jobs --jq '.jobs[] | select(.name == "caching" and .conclusion == "failure") | .databaseId')
if [[ -n "$jobID" ]]; then
	patch=$(gh api --allow-escape-sequences "repos/{owner}/{repo}/actions/jobs/$jobID/logs" \
		| sed -E 's/^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:.]+Z ?//; s/\x1b\[[0-9;]*[A-Za-z]//g' \
		| awk '/^##\[group\]Run git --no-pager diff --cached/ {step=1; next} step && /^##\[error\]/ {exit} step && /^diff --git / {diff=1} diff {print ($0 == "" ? " " : $0)}')
	if [[ -n "$patch" ]]; then
		# The diff is against the committed recipe, not one the CLIs run may have rewritten
		git apply --numstat <<<"$patch" | cut -f3 | xargs git checkout HEAD --
		git apply <<<"$patch"
	fi
fi


"$repo_root"/hack/gen.sh
