Base URL of a read-only store of build results, e.g. an R2 bucket's public custom domain.

Results get reused without a runner (`$CARGOGREEN_RUNNER=none`, or with experiment `unpackedresults`): one missing from the local cache is then looked for in the store, under the name it would have locally, e.g. `$CARGOGREEN_RESULTS_BASE_URL/5a/out-5a5a5a5a5a5a5a5a-0123456789abcdef.tar.zst` (named after its stage and its recipe).
It is kept only when it matches its `.tar.zst.sha256` sidecar. Any remote failure counts as a miss.
So are the OS packages bases install, as pinned (under `debs/`): recipes name them, and without a runner there's nothing to pin them with.

**Results contain executables (build scripts, proc-macros) that get run: only use a store you trust.**

Unset by default. Nothing gets fetched nor published when offline (`$CARGO_NET_OFFLINE=true`).

*Use by setting this environment variable (no `Cargo.toml` setting):*
```shell
export CARGOGREEN_RESULTS_BASE_URL="https://results.example.com"
```

