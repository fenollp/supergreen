//! The runner's build cache has limits: past them, its cleanups drop what builds will then redo.
//!
//! BuildKit (cf. its `cmd/buildkitd/config`) by default keeps at most `min(100GB, 80%)` of its disk,
//! less if that is needed to leave 20% of it free, but never goes below `min(10GB, 10%)`:
//! what is *reserved*. Which is all a build gets to count on, on a rather full disk.
//!
//! Nor can it take in all Containerfiles: past some size, builds fail with nothing to retry.

use anyhow::{Error, anyhow};
use camino::Utf8Path;
use log::warn;
use serde::Deserialize;

use crate::{PKG, buildkitd, green::Green, lockfile::CargoLock, progress::parse_size, sys::fs};

/// Bytes per locked package
const PER_PACKAGE: u64 = 10_000_000;
/// Images and such, whatever the project
const BASE: u64 = 5_000_000_000;

/// BuildKit's defaults
const DEFAULT_RESERVED: u64 = 10_000_000_000;
const DEFAULT_MAX_USED: u64 = 100_000_000_000;

/// How full of what it may hold a cache gets before we speak up, in percents
const NEARLY: u64 = 90;

/// What the build cache of a project with that many locked packages may be expected to weigh.
/// A rough guess.
#[must_use]
fn cache_needed(packages: usize) -> u64 {
    BASE.saturating_add(PER_PACKAGE.saturating_mul(packages as u64))
}

/// What a builder is to be set to reserve, for a cache expected to weigh `needed`.
/// `None` when BuildKit's default is enough.
#[must_use]
fn to_reserve(needed: u64) -> Option<u64> {
    (needed > DEFAULT_RESERVED).then(|| needed.min(DEFAULT_MAX_USED))
}

/// The most a cache may be set to hold, for `reserved` bytes
#[must_use]
fn max_used_for(reserved: u64) -> u64 {
    reserved.max(DEFAULT_MAX_USED)
}

/// What the builder's cache should reserve for the project at hand, told by its lockfile.
/// Nothing to go by when `install`ing: cargo only resolves dependencies later.
#[must_use]
pub(crate) fn reserve_for(green: &Green) -> Option<u64> {
    if std::env::args().any(|arg| arg == "install") {
        return None;
    }
    let lock = CargoLock::read(&green.computed.paths.wroot).ok()?;
    to_reserve(cache_needed(lock.crates().len()))
}

/// What a builder is to be (re)created reserving, given what it `reserved` if it exists.
/// Never shrunk by being recreated.
#[must_use]
pub(crate) fn keeping(reserve: Option<u64>, reserved: Option<u64>) -> Option<u64> {
    reserve.max(reserved.and_then(to_reserve))
}

/// Has the cache cleanups spare `reserve` bytes. All sizes get set, for none to default to zero.
pub(crate) fn reserving(config: &mut buildkitd::Config, reserve: u64) {
    let oci = config.worker.entry("oci".to_owned()).or_default();
    oci.gc = Some(true);
    oci.reserved_space = Some(reserve.to_string());
    oci.max_used_space = Some(max_used_for(reserve).to_string());
    oci.min_free_space = Some("20%".to_owned()); // BuildKit's default
}

/// The size `buildx du` ends with, e.g. `Total:\t\t36.77GB`
#[must_use]
pub(crate) fn total_du(stdout: &str) -> Option<u64> {
    let total = stdout.lines().rev().find_map(|line| line.strip_prefix("Total:"))?;
    parse_size(total.trim())
}

/// One rule of a builder's garbage collection, as `buildx ls --format=json` tells of it.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct GcPolicy {
    /// Whether it applies to all there is in the cache
    pub(crate) all: bool,
    pub(crate) reserved_space: u64,
    pub(crate) max_used_space: u64,
    pub(crate) min_free_space: u64,
}

impl GcPolicy {
    /// How much a cleanup leaves of a cache holding `used` with `free` left on its disk.
    /// As BuildKit's `calculateKeepBytes`.
    #[must_use]
    fn keeps(&self, used: u64, free: Option<u64>) -> u64 {
        let mut keep = self.max_used_space;
        if let Some(excess) = free.and_then(|free| self.min_free_space.checked_sub(free))
            && excess > 0
        {
            let freed = used.saturating_sub(excess);
            keep = if keep == 0 { freed } else { keep.min(freed) };
        }
        keep.max(self.reserved_space)
    }

    /// What to say of a cache that is about to be cleaned, if it is.
    #[must_use]
    pub(crate) fn nearly_full(&self, used: u64, free: Option<u64>) -> Option<String> {
        let keeps = self.keeps(used, free);
        if keeps == 0 || used < keeps / 100 * NEARLY {
            return None;
        }
        let gb = |bytes: u64| bytes / 1_000_000_000;
        let disk = if keeps < self.max_used_space { ", as its disk is short on space" } else { "" };
        Some(format!(
            "The builder's cache holds {used}GB of the {keeps}GB its cleanups keep{disk}: expect rebuilds.",
            used = gb(used),
            keeps = gb(keeps),
        ))
    }
}

/// Containerfiles from this size on may be too big for BuildKit to take in (see [`is_too_big`]):
/// ~4 times this is what gRPC caps messages at, less some room.
const MAY_BE_TOO_BIG: u64 = 3 << 20;

/// Whether BuildKit may refuse that Containerfile for its size. Quiet about failing to tell.
#[must_use]
pub(crate) fn may_be_too_big(containerfile: &Utf8Path) -> bool {
    fs().read_to_string(containerfile).is_ok_and(|txt| txt.len() as u64 >= MAY_BE_TOO_BIG)
}

/// Says why, if BuildKit failed to build `containerfile` for it being too big.
#[must_use]
pub(crate) fn explain_if_too_big(containerfile: &Utf8Path, e: Error) -> Error {
    if is_too_big(&e) { too_big(containerfile, &e) } else { e }
}

/// BuildKit's frontend sends the daemon a request ~4 times the size of its Containerfile,
/// which gRPC caps at 16MiB. <https://github.com/moby/buildkit/issues/6097>
/// Over HTTP/2 this may instead show as a `COMPRESSION_ERROR`, believed to be the same issue.
/// <https://github.com/moby/buildkit/issues/5217>
/// A big enough Containerfile (16MiB too) isn't even read.
#[must_use]
pub(crate) fn is_too_big(e: &Error) -> bool {
    let e = e.to_string();
    (e.contains("ResourceExhausted") && e.contains("message larger than max"))
        || e.contains("connection error: COMPRESSION_ERROR")
        || e.contains("Dockerfile exceeds maximum allowed size")
}

/// Says why BuildKit can't take this Containerfile in: there's nothing to retry.
#[must_use]
fn too_big(containerfile: &Utf8Path, e: &Error) -> Error {
    let mib = fs().read_to_string(containerfile).map_or(0, |txt| txt.len() >> 20);
    warn!("too big to build ({mib}MiB): {e}");
    anyhow!(
        r#"
    {containerfile} ({mib}MiB) is too big for BuildKit to build:
    its gRPC messages are capped at 16MiB, and sending a Containerfile takes ~4 times its size.
    See https://github.com/moby/buildkit/issues/6097
    The crate depends on too many others for `{PKG}` to build it, for now.
    {e}
"#
    )
}

#[cfg(test)]
mod sixteen_mib_ought_to_be_enough_for_anybody {
    use anyhow::anyhow;

    use super::{MAY_BE_TOO_BIG, is_too_big, may_be_too_big};
    use crate::sys::{Sys, fake::FakeFs};

    #[test]
    fn may_be_too_big_from_some_size_on() {
        let fs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        let (small, big) = ("/small.Dockerfile", "/big.Dockerfile");
        fs.file(small, "x".repeat(MAY_BE_TOO_BIG as usize - 1));
        fs.file(big, "x".repeat(MAY_BE_TOO_BIG as usize));
        assert!(!may_be_too_big(small.into()));
        assert!(may_be_too_big(big.into()));
        assert!(!may_be_too_big("/none".into()), "can't tell");
    }

    #[test]
    fn too_big_for_the_runner() {
        let e = anyhow!(
            "Runner failed to build: failed to solve: ResourceExhausted: trying to send message larger than max (16939723 vs. 16777216)"
        );
        assert!(is_too_big(&e));
        assert!(is_too_big(&anyhow!(
            "Runner failed to build: failed to receive status: rpc error: code = Unavailable desc = error reading from server: connection error: COMPRESSION_ERROR"
        )));
        assert!(is_too_big(&anyhow!(
            "Runner failed to build: failed to solve: failed to read dockerfile: Dockerfile exceeds maximum allowed size of 16777216 bytes"
        )));
        assert!(!is_too_big(&anyhow!(
            "Runner failed to build: failed to solve: ResourceExhausted: no space"
        )));
    }
}

#[cfg(test)]
mod brim_full {
    use super::{DEFAULT_MAX_USED, GcPolicy, cache_needed, reserving, to_reserve, total_du};
    use crate::buildkitd;

    const GB: u64 = 1_000_000_000;

    /// As seen on a 441GiB disk
    const DEFAULTS: GcPolicy = GcPolicy {
        all: true,
        reserved_space: 10 * GB,
        max_used_space: 100 * GB,
        min_free_space: 89 * GB,
    };

    #[test]
    fn only_big_projects_need_more_than_the_defaults() {
        assert_eq!(to_reserve(cache_needed(100)), None);
        assert_eq!(to_reserve(cache_needed(1781)), Some(22_810_000_000));
        assert_eq!(to_reserve(cache_needed(100_000)), Some(DEFAULT_MAX_USED));
    }

    #[test_case::test_case(37, Some(200), false; "room to spare")]
    #[test_case::test_case(95, Some(200), true; "near the cap")]
    #[test_case::test_case(95, None, true; "near the cap of an unseen disk")]
    #[test_case::test_case(37, Some(60), true; "disk short: cleaned down to 10GB")]
    #[test_case::test_case(5, Some(60), false; "disk short: yet under the reserve")]
    fn speaks_up_before_cleanups_bite(used: u64, free: Option<u64>, warns: bool) {
        let said = DEFAULTS.nearly_full(used * GB, free.map(|free| free * GB));
        assert_eq!(said.is_some(), warns, "{said:?}");
    }

    #[test_case::test_case("Reclaimable:\t1GB\nTotal:\t\t36.77GB\n", Some(36_770_000_000))]
    #[test_case::test_case("ID\tRECLAIMABLE\n", None)]
    fn totals_of_du(stdout: &str, total: Option<u64>) {
        assert_eq!(total_du(stdout), total);
    }

    #[test]
    fn reserving_sets_all_sizes() {
        let mut config = buildkitd::Config::default();
        reserving(&mut config, 40 * GB);
        assert_eq!(
            toml::to_string_pretty(&config).unwrap(),
            r#"[worker.oci]
gc = true
reservedSpace = "40000000000"
maxUsedSpace = "100000000000"
minFreeSpace = "20%"
"#
        );
    }
}
