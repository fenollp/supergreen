#!/usr/bin/env -S bash -eu
set -o pipefail

repo_root=$(realpath "$(dirname "$(dirname "$0")")")
source "$repo_root"/hack/ck.sh

# Usage:  $0                              #=> generate CI



postbin_steps() {
    local toolchain=${1:-}; shift $(( $# > 0 ))
    [[ $# -eq 0 ]]
    # Nothing given: the action's own default (an empty input would not be it)
    [[ "$toolchain" = '' ]] || toolchain=$'\n'"        toolchain: $toolchain"
    cat <<EOF
    - uses: $action__checkout
      with:
        persist-credentials: false
    - uses: ./.github/actions/rust-toolchain
      with:$toolchain
        cache: false  # cargo-green is what caches target/
$(restore_bin)
$(restore_builder_data)
$(login_to_readonly_hub)

$(cache_cargo_fetch)
$(cargo_green_setup)
    - run: cargo fetch
    - run: cargo green supergreen env
EOF
}

try_then_fallback_single_threaded() {
    cat <<EOF
    - name: 🔵 $*
      id: do-try
      timeout-minutes: 11
      continue-on-error: true
      run: |
$(unset_action_envs)
        $* |& tee ../_
    - name: $* --jobs=1
      id: do-try-jobs1
      timeout-minutes: 11
      if: \${{ steps.do-try.outcome == 'failure' }}
      run: |
$(unset_action_envs)
        $* --jobs=1 |& tee ../_
$(postconds ../_)
EOF
}

run_again_ensuring_freshly_result() {
    cat <<EOF
    - name: Ensure running the same command twice without modifications...
      run: |
$(unset_action_envs)
        $* |& tee ../_
$(postcond_fresh ../_)
$(postconds ../_)
EOF
}

bin_jobdef() {
    local name=$1; shift
    [[ $# -eq 0 ]]
    cat <<EOF
$(jobdef "$name")
    needs: bin
    env:
      RUST_BACKTRACE: 1
      CARGOGREEN_EXPERIMENT: rerunsfail
      CARGOGREEN_LOG: trace
      CARGOGREEN_LOG_PATH: logs.txt
EOF
}


cat <<EOF
on:
  push:
  # Lets closing then reopening a PR start CI: pushes made with GITHUB_TOKEN (e.g. the audit-fix PR) trigger no push event.
  pull_request:
    types: [reopened]
  workflow_dispatch:
name: Self
permissions: {}
jobs:


$(bin_job)


$(bin_jobdef 'naked')
    steps:
$(postbin_steps)
$(cache_usage)
    - name: 🔵 cargo vs cargo green (NAKED)
      run: |
$(unset_action_envs)
        diff <(cargo) <(cargo green |& tee ../_)
$(postconds ../_)
$(cache_usage)


$(bin_jobdef 'fetches')
    steps:
$(postbin_steps)
$(cache_usage)
    - name: cargo green fetch
      run: |
$(unset_action_envs)
        cargo green fetch |& tee ../_
$(postconds ../_)
$(cache_usage)


$(bin_jobdef 'security')
    steps:
$(postbin_steps)
    - name: 🔵 sandboxes hold against a hostile build.rs and proc-macro
      run: |
$(unset_action_envs)
        build=0 ./hack/security.sh |& tee ../_
$(postconds ../_)


$(bin_jobdef 'installs')
    steps:
$(postbin_steps)
$(cache_usage)
$(try_then_fallback_single_threaded cargo green install --locked --force --path=./cargo-green)
$(cache_usage)


$(bin_jobdef 'taplo')
    steps:
$(postbin_steps)
    - uses: ./.github/actions/install-action
      with:
        tool: taplo-cli
    - name: Cargo.toml files are formatted
      run: |
        taplo format \$(git ls-files | grep Cargo.toml)
        git --no-pager diff --exit-code


$(bin_jobdef 'audits')
    steps:
$(postbin_steps)
    - uses: ./.github/actions/install-action
      with:
        tool: cargo-audit
$(cache_usage)
    - name: 🔵 cargo audit net=ON cache=OFF remote=OFF
      run: |
$(unset_action_envs)
        cargo green audit |& tee ../_
    - run: grep Scanning ../_
$(postconds ../_)
$(cache_usage)

# A separate job so that write permissions never reach a job building (thus running) dependencies' code.
# NOTE: requires the repository setting "Allow GitHub Actions to create and approve pull requests".
$(jobdef 'audits-fix')
    needs: audits
    if: \${{ always() && needs.audits.result == 'failure' && startsWith(github.ref, 'refs/heads/') && ! startsWith(github.ref, 'refs/heads/dependabot/') && github.ref != 'refs/heads/audit-fix' }}
    permissions:
      actions: write
      contents: write
      pull-requests: write
    steps:
    - uses: $action__checkout
      with:
        ref: main
        persist-credentials: false
    - uses: ./.github/actions/rust-toolchain
    - name: Install cargo-audit with \`fix\` (prebuilt binaries lack this feature)
      run: cargo install --locked --features=fix cargo-audit
    - name: Fix vulnerable dependencies
      id: fix
      run: |
        cargo audit --json >../audit.json || true
        jq -r '.vulnerabilities.list[] | .package | "\(.name)@\(.version)"' ../audit.json | sort -u >../vulnerable.txt
        if ! [[ -s ../vulnerable.txt ]]; then
          echo "No vulnerable dependency: audits failed for another reason"
          exit
        fi
        cargo audit fix || true
        cargo audit || true
        if git diff --quiet Cargo.lock; then
          echo "No patched versions available (yet) for:" && cat ../vulnerable.txt
          exit
        fi
        {
          echo 'Found by \`cargo audit\` then updated with \`cargo audit fix\`:'
          echo
          jq -r '.vulnerabilities.list[] | "- [\(.advisory.id)](\(.advisory.url // "https://rustsec.org/advisories/\(.advisory.id)")) \(.package.name)@\(.package.version): \(.advisory.title)"' ../audit.json
          echo
          echo 'Close and reopen PR to trigger CI'
        } >../body.md
        echo changed=true >>"\$GITHUB_OUTPUT"
    - name: Open or update PR
      if: steps.fix.outputs.changed == 'true'
      env:
        GH_TOKEN: \${{ github.token }}
      run: |
        branch=audit-fix
        remote="https://x-access-token:\$GH_TOKEN@github.com/\$GITHUB_REPOSITORY"
        open=\$(gh pr view "\$branch" --json state --jq .state 2>/dev/null || true)
        # Every push of any branch gets here while main is vulnerable: pushing the same fix again
        # would replace the PR's commit with a new one, leaving its CI runs for nothing.
        if [[ "\$open" == OPEN ]] \\
          && git fetch --depth=1 "\$remote" "refs/heads/\$branch" \\
          && git diff --quiet FETCH_HEAD -- Cargo.lock; then
          echo "PR for \$branch already has this fix"
          exit
        fi
        git config user.name 'github-actions[bot]'
        git config user.email 'action@github.com'
        git switch -c "\$branch"
        git commit -m 'chore(deps): update vulnerable dependencies' -- Cargo.lock
        git push --force "\$remote" "HEAD:refs/heads/\$branch"
        if [[ "\$open" == OPEN ]]; then
          gh pr edit "\$branch" --body-file ../body.md
        else
          gh pr create --base main --head "\$branch" --title 'chore(deps): update vulnerable dependencies' --body-file ../body.md
        fi
        # Pushes made with GITHUB_TOKEN trigger no workflow runs, but workflow_dispatch events do.
        gh workflow run self.yml --ref "\$branch"


$(bin_jobdef 'udeps')
    steps:
$(postbin_steps $nightly)
    - uses: ./.github/actions/install-action
      with:
        tool: cargo-udeps
$(cache_usage)
$(try_then_fallback_single_threaded cargo +$nightly green udeps --all-targets)
$(cache_usage)

$(bin_jobdef 'udeps-bis')
    steps:
$(postbin_steps $nightly)
    - uses: ./.github/actions/install-action
      with:
        tool: cargo-udeps
$(cache_usage)
$(try_then_fallback_single_threaded cargo green +$nightly udeps --all-targets)
$(cache_usage)


$(bin_jobdef 'builds')
    steps:
$(postbin_steps)
$(cache_usage)
$(try_then_fallback_single_threaded cargo green build --all-targets --all-features --locked --frozen --offline)
$(cache_usage)
$(run_again_ensuring_freshly_result cargo green build --all-targets --all-features --locked --frozen --offline)
$(cache_usage)


$(bin_jobdef 'tests')
    steps:
$(postbin_steps)
$(cache_usage)
$(try_then_fallback_single_threaded cargo green test --all-targets --all-features --locked --frozen --offline)
$(cache_usage)
$(run_again_ensuring_freshly_result cargo green test --all-targets --all-features --locked --frozen --offline)
$(cache_usage)


$(bin_jobdef 'checks')
    steps:
$(postbin_steps)
$(cache_usage)
$(try_then_fallback_single_threaded cargo green check --all-targets --all-features --locked --frozen --offline)
$(cache_usage)
$(run_again_ensuring_freshly_result cargo green check --all-targets --all-features --locked --frozen --offline)
$(cache_usage)


$(bin_jobdef 'docs')
    steps:
$(postbin_steps)
$(cache_usage)
$(try_then_fallback_single_threaded "RUSTDOCFLAGS='-D warnings'" cargo doc --locked --frozen --offline --all-features --no-deps)
$(cache_usage)
$(run_again_ensuring_freshly_result "RUSTDOCFLAGS='-D warnings'" cargo doc --locked --frozen --offline --all-features --no-deps)
$(cache_usage)


$(bin_jobdef 'packages')
    steps:
$(postbin_steps)
$(cache_usage)
$(try_then_fallback_single_threaded cargo green package --all-features --locked --frozen --offline)
$(cache_usage)
# FIXME: 'Dirty [..]: the file src/[..] has changed ([..], 19s after last build at [..])'
# \$(run_again_ensuring_freshly_result cargo green package --all-features --locked --frozen --offline)
# \$(cache_usage)


$(bin_jobdef 'clippy')
    steps:
$(postbin_steps)
    - run: rustup component add clippy
$(cache_usage)
$(try_then_fallback_single_threaded cargo green clippy --all-targets --all-features --locked --frozen --offline)
$(cache_usage)
$(run_again_ensuring_freshly_result cargo green clippy --all-targets --all-features --locked --frozen --offline)
$(cache_usage)
EOF
